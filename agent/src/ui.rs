//! UiAutomation, held open for the life of the agent.
//!
//! This is where the speed comes from. `uiautomator dump` connects, waits for the screen to
//! be quiet, walks the tree and disconnects on every call (2.1 s measured). Appium keeps the
//! connection but waits for 500 ms of silence before every lookup. We connect once, read
//! the tree from the accessibility cache the connection keeps up to date, and only wait for
//! the screen to settle right after an action of our own, with a short quiet window.

use std::time::{Duration, Instant};
use crate::cover::{self, Place};
use crate::jni::{v_bool, v_float, v_int, v_long, v_obj, Env, JResult, Obj};
use jni_sys::{jclass, jfieldID, jmethodID};
use serde::Serialize;

/// `AccessibilityServiceInfo` flags: report every view (not only "important" ones, like
/// `uiautomator dump` and Appium's defaults), report view ids, see every interactive window.
const FLAG_INCLUDE_NOT_IMPORTANT_VIEWS: i32 = 0x2;
const FLAG_REPORT_VIEW_IDS: i32 = 0x10;
const FLAG_RETRIEVE_INTERACTIVE_WINDOWS: i32 = 0x40;

const ACTION_DOWN: i32 = 0;
const ACTION_UP: i32 = 1;
const ACTION_MOVE: i32 = 2;
const SOURCE_TOUCHSCREEN: i32 = 0x1002;
const SOURCE_KEYBOARD: i32 = 0x101;
const ACTION_SET_TEXT: i32 = 0x0020_0000;
const FOCUS_INPUT: i32 = 1;

/// One visible node, as `dump` returns it.
#[derive(Serialize, Clone, Debug, Hash, PartialEq)]
pub struct UiNode {
    pub package: String,
    pub text: String,
    /// The part of `resource-id` after `/` (Compose `testTag` lands here).
    pub id: String,
    pub desc: String,
    /// What an input shows while it is empty (`placeholder` on a web page). A native input also
    /// gives it as its `text` then; one on a web page gives no text at all.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hint: String,
    pub clickable: bool,
    pub bounds: Bounds,
    /// Something drawn later that takes touches (a popup, a sheet, its dimmed backdrop) lies over
    /// all of it. Android still reports such a node as visible to the user.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub covered: bool,
    /// Drawn by a web page: a WebView, or anything inside one.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub web: bool,
    /// A picture or an icon, by the class it reports; one on a web page counts too.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub image: bool,
    /// checked · selected · focused, as bits. Not sent; only part of the screen signature,
    /// so that toggling a switch or focusing a field counts as the screen reacting.
    #[serde(skip)]
    pub state: u8,
}

#[derive(Serialize, Clone, Copy, Debug, Default, Hash, PartialEq)]
pub struct Bounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Bounds {
    pub fn contains(&self, o: &Bounds) -> bool {
        self.left <= o.left && self.top <= o.top && self.right >= o.right && self.bottom >= o.bottom
    }

    pub fn center(&self) -> (f32, f32) {
        ((self.left + self.right) as f32 / 2.0, (self.top + self.bottom) as f32 / 2.0)
    }
}

/// A dialog in front: the app's own, or the system asking for a permission.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Alert {
    pub title: String,
    pub texts: Vec<String>,
    pub buttons: Vec<String>,
    /// Whose it is. A permission request belongs to the system's permission controller.
    pub package: String,
    #[serde(skip)]
    pub places: Vec<UiNode>,
}

/// Method ids looked up once at start.
pub struct Ui {
    env: Env,
    automation: Obj,

    disconnect: jmethodID,
    get_root: jmethodID,
    get_windows: jmethodID,
    list_size: jmethodID,
    list_get: jmethodID,
    window_type: jmethodID,
    inject: jmethodID,
    /// Android 11 and later: also says whether to wait for window animations.
    inject_now: Option<jmethodID>,
    /// Android 11 and later.
    finish_animations: Option<jmethodID>,
    /// Android 14 and later.
    clear_cache: Option<jmethodID>,
    get_info: jmethodID,
    set_info: jmethodID,
    wait_for_idle: jmethodID,

    node_child_count: jmethodID,
    node_child: jmethodID,
    node_text: jmethodID,
    node_desc: jmethodID,
    node_id: jmethodID,
    node_package: jmethodID,
    node_class: jmethodID,
    node_clickable: jmethodID,
    node_long_clickable: jmethodID,
    node_scrollable: jmethodID,
    node_order: jmethodID,
    node_visible: jmethodID,
    node_checked: jmethodID,
    node_selected: jmethodID,
    node_focused: jmethodID,
    node_bounds: jmethodID,
    node_find_focus: jmethodID,
    node_perform: jmethodID,
    node_refresh: jmethodID,
    node_password: jmethodID,
    /// API 26+. Before that a hint cannot be told from text.
    node_hint_shown: Option<jmethodID>,
    /// API 26+.
    node_hint: Option<jmethodID>,

    to_string: jmethodID,
    rect_cls: jclass,
    rect_new: jmethodID,
    rect_left: jfieldID,
    rect_top: jfieldID,
    rect_right: jfieldID,
    rect_bottom: jfieldID,

    clock: jclass,
    uptime: jmethodID,
    motion_cls: jclass,
    motion_obtain: jmethodID,
    motion_source: jmethodID,
    motion_recycle: jmethodID,
    key_cls: jclass,
    key_new: jmethodID,
    key_source: jmethodID,
    bundle_cls: jclass,
    bundle_new: jmethodID,
    bundle_put: jmethodID,

    /// How far a finger moves before Android takes it for a scroll (8 dp), in px.
    slop: f32,
    displays: Obj,
    display_info: jmethodID,
    display_width: jfieldID,
    display_height: jfieldID,
}

/// A node to touch.
pub struct Target {
    /// Its number in the walk.
    pub at: usize,
    pub node: UiNode,
    /// Its window is not sliding in.
    pub arrived: bool,
}

/// What came of offering text to the focused input.
enum Offer {
    Taken,
    Refused,
    NoInput,
}

impl Ui {
    pub fn connect(env: Env) -> JResult<Self> {
        let g = |c: jclass| env.global(c) as jclass;

        // app_process does not prepare a main looper, and the accessibility client builds its
        // handler on it. `uiautomator` and scrcpy prepare it the same way.
        let looper_cls = env.class("android/os/Looper")?;
        env.static_void(looper_cls, env.static_method(looper_cls, "prepareMainLooper", "()V")?, &[])?;

        // UiAutomation needs a looper thread for its accessibility callbacks.
        let ht_cls = env.class("android/os/HandlerThread")?;
        let ht = env.new_object(
            ht_cls,
            env.method(ht_cls, "<init>", "(Ljava/lang/String;)V")?,
            &[v_obj(env.new_string("tapify-ui")?)],
        )?;
        env.void(ht, env.method(ht_cls, "start", "()V")?, &[])?;
        let looper = env.obj(ht, env.method(ht_cls, "getLooper", "()Landroid/os/Looper;")?, &[])?;

        // The same pair `uiautomator` builds in UiAutomationShellWrapper.
        let conn_cls = env.class("android/app/UiAutomationConnection")?;
        let conn = env.new_object(conn_cls, env.method(conn_cls, "<init>", "()V")?, &[])?;
        let ua_cls = env.class("android/app/UiAutomation")?;
        let ctor = env.method(ua_cls, "<init>", "(Landroid/os/Looper;Landroid/app/IUiAutomationConnection;)V")?;
        let automation = env.global(env.new_object(ua_cls, ctor, &[v_obj(looper), v_obj(conn)])?);
        env.void(automation, env.method(ua_cls, "connect", "()V")?, &[])?;

        let info_cls = env.class("android/accessibilityservice/AccessibilityServiceInfo")?;
        let get_info = env.method(ua_cls, "getServiceInfo", "()Landroid/accessibilityservice/AccessibilityServiceInfo;")?;
        let set_info = env.method(ua_cls, "setServiceInfo", "(Landroid/accessibilityservice/AccessibilityServiceInfo;)V")?;
        let flags = env.field(info_cls, "flags", "I")?;
        let info = env.obj(automation, get_info, &[])?;
        let f = env.get_int(info, flags);
        env.set_int(info, flags, f | FLAG_INCLUDE_NOT_IMPORTANT_VIEWS | FLAG_REPORT_VIEW_IDS | FLAG_RETRIEVE_INTERACTIVE_WINDOWS);
        env.void(automation, set_info, &[v_obj(info)])?;

        let node = env.class("android/view/accessibility/AccessibilityNodeInfo")?;
        let node_ret = "()Landroid/view/accessibility/AccessibilityNodeInfo;";
        let rect_cls = g(env.class("android/graphics/Rect")?);
        let clock = g(env.class("android/os/SystemClock")?);
        let motion_cls = g(env.class("android/view/MotionEvent")?);
        let key_cls = g(env.class("android/view/KeyEvent")?);
        let bundle_cls = g(env.class("android/os/Bundle")?);
        let object = env.class("java/lang/Object")?;
        let res_cls = env.class("android/content/res/Resources")?;
        let res = env.static_obj(res_cls, env.static_method(res_cls, "getSystem", "()Landroid/content/res/Resources;")?, &[])?;
        let metrics = env.obj(res, env.method(res_cls, "getDisplayMetrics", "()Landroid/util/DisplayMetrics;")?, &[])?;
        let dpi = env.get_int(metrics, env.field(env.class("android/util/DisplayMetrics")?, "densityDpi", "I")?);
        // Those metrics give the size as 0 outside an app, so it comes from the display itself.
        let list = env.class("java/util/List")?;
        let window = env.class("android/view/accessibility/AccessibilityWindowInfo")?;
        let displays_cls = env.class("android/hardware/display/DisplayManagerGlobal")?;
        let displays = env.static_method(displays_cls, "getInstance", "()Landroid/hardware/display/DisplayManagerGlobal;")?;
        let display_cls = env.class("android/view/DisplayInfo")?;

        Ok(Self {
            env,
            automation,
            disconnect: env.method(ua_cls, "disconnect", "()V")?,
            get_windows: env.method(ua_cls, "getWindows", "()Ljava/util/List;")?,
            list_size: env.method(list, "size", "()I")?,
            list_get: env.method(list, "get", "(I)Ljava/lang/Object;")?,
            window_type: env.method(window, "getType", "()I")?,
            get_root: env.method(ua_cls, "getRootInActiveWindow", node_ret)?,
            inject: env.method(ua_cls, "injectInputEvent", "(Landroid/view/InputEvent;Z)Z")?,
            inject_now: env.method(ua_cls, "injectInputEvent", "(Landroid/view/InputEvent;ZZ)Z").ok(),
            finish_animations: env.method(ua_cls, "syncInputTransactions", "(Z)V").ok(),
            clear_cache: env.method(ua_cls, "clearCache", "()Z").ok(),
            get_info,
            set_info,
            wait_for_idle: env.method(ua_cls, "waitForIdle", "(JJ)V")?,
            node_child_count: env.method(node, "getChildCount", "()I")?,
            node_child: env.method(node, "getChild", "(I)Landroid/view/accessibility/AccessibilityNodeInfo;")?,
            node_text: env.method(node, "getText", "()Ljava/lang/CharSequence;")?,
            node_desc: env.method(node, "getContentDescription", "()Ljava/lang/CharSequence;")?,
            node_id: env.method(node, "getViewIdResourceName", "()Ljava/lang/String;")?,
            node_package: env.method(node, "getPackageName", "()Ljava/lang/CharSequence;")?,
            node_class: env.method(node, "getClassName", "()Ljava/lang/CharSequence;")?,
            node_clickable: env.method(node, "isClickable", "()Z")?,
            node_long_clickable: env.method(node, "isLongClickable", "()Z")?,
            node_scrollable: env.method(node, "isScrollable", "()Z")?,
            node_order: env.method(node, "getDrawingOrder", "()I")?,
            node_visible: env.method(node, "isVisibleToUser", "()Z")?,
            node_checked: env.method(node, "isChecked", "()Z")?,
            node_selected: env.method(node, "isSelected", "()Z")?,
            node_focused: env.method(node, "isFocused", "()Z")?,
            node_bounds: env.method(node, "getBoundsInScreen", "(Landroid/graphics/Rect;)V")?,
            node_find_focus: env.method(node, "findFocus", "(I)Landroid/view/accessibility/AccessibilityNodeInfo;")?,
            node_perform: env.method(node, "performAction", "(ILandroid/os/Bundle;)Z")?,
            node_refresh: env.method(node, "refresh", "()Z")?,
            node_password: env.method(node, "isPassword", "()Z")?,
            node_hint_shown: env.method(node, "isShowingHintText", "()Z").ok(),
            node_hint: env.method(node, "getHintText", "()Ljava/lang/CharSequence;").ok(),
            to_string: env.method(object, "toString", "()Ljava/lang/String;")?,
            rect_new: env.method(rect_cls, "<init>", "()V")?,
            rect_left: env.field(rect_cls, "left", "I")?,
            rect_top: env.field(rect_cls, "top", "I")?,
            rect_right: env.field(rect_cls, "right", "I")?,
            rect_bottom: env.field(rect_cls, "bottom", "I")?,
            rect_cls,
            uptime: env.static_method(clock, "uptimeMillis", "()J")?,
            clock,
            motion_obtain: env.static_method(motion_cls, "obtain", "(JJIFFI)Landroid/view/MotionEvent;")?,
            motion_source: env.method(motion_cls, "setSource", "(I)V")?,
            motion_recycle: env.method(motion_cls, "recycle", "()V")?,
            motion_cls,
            key_new: env.method(key_cls, "<init>", "(JJIIIIIII)V")?,
            key_source: env.method(key_cls, "setSource", "(I)V")?,
            key_cls,
            bundle_new: env.method(bundle_cls, "<init>", "()V")?,
            bundle_put: env.method(bundle_cls, "putCharSequence", "(Ljava/lang/String;Ljava/lang/CharSequence;)V")?,
            bundle_cls,
            slop: 8.0 * dpi as f32 / 160.0,
            displays: env.global(env.static_obj(displays_cls, displays, &[])?),
            display_info: env.method(displays_cls, "getDisplayInfo", "(I)Landroid/view/DisplayInfo;")?,
            display_width: env.field(display_cls, "logicalWidth", "I")?,
            display_height: env.field(display_cls, "logicalHeight", "I")?,
        })
    }

    /// Give the device's single UiAutomation slot back (Appium, `uiautomator` need it).
    pub fn disconnect(&self) {
        let _ = self.env.void(self.automation, self.disconnect, &[]);
    }

    fn char_seq(&self, o: Obj) -> JResult<String> {
        if Env::is_null(o) {
            return Ok(String::new());
        }
        let s = self.env.obj(o, self.to_string, &[])?;
        Ok(self.env.string(s)?.unwrap_or_default())
    }

    fn root(&self) -> JResult<Option<Obj>> {
        let r = self.env.obj(self.automation, self.get_root, &[])?;
        Ok((!Env::is_null(r)).then_some(r))
    }

    fn node(&self, n: Obj) -> JResult<UiNode> {
        let e = self.env;
        let rect = e.new_object(self.rect_cls, self.rect_new, &[])?;
        e.void(n, self.node_bounds, &[v_obj(rect)])?;
        let id = e.string(e.obj(n, self.node_id, &[])?)?.unwrap_or_default();
        let clickable = e.bool(n, self.node_clickable, &[])?;
        // Every input can be clicked, so the rest of the screen is not asked.
        let hint = match self.node_hint {
            Some(m) if clickable => self.char_seq(e.obj(n, m, &[])?)?,
            _ => String::new(),
        };
        Ok(UiNode {
            package: self.char_seq(e.obj(n, self.node_package, &[])?)?,
            text: self.char_seq(e.obj(n, self.node_text, &[])?)?,
            id: id.rsplit('/').next().unwrap_or("").to_string(),
            desc: self.char_seq(e.obj(n, self.node_desc, &[])?)?,
            hint,
            clickable,
            covered: false,
            web: false,
            image: false,
            state: e.bool(n, self.node_checked, &[])? as u8
                | (e.bool(n, self.node_selected, &[])? as u8) << 1
                | (e.bool(n, self.node_focused, &[])? as u8) << 2,
            bounds: Bounds {
                left: e.get_int(rect, self.rect_left),
                top: e.get_int(rect, self.rect_top),
                right: e.get_int(rect, self.rect_right),
                bottom: e.get_int(rect, self.rect_bottom),
            },
        })
    }

    /// Walk the visible tree depth-first, like `uiautomator dump` (which also skips nodes
    /// that are not visible to the user), noting where each node sits.
    /// Given `buttons`, also notes which nodes are buttons.
    fn walk(&self, n: Obj, parent: Option<usize>, nodes: &mut Vec<UiNode>, places: &mut Vec<Place>, mut buttons: Option<&mut Vec<usize>>) -> JResult<()> {
        let e = self.env;
        if !e.bool(n, self.node_visible, &[])? {
            return Ok(());
        }
        let mut node = self.node(n)?;
        // Subclasses report this name too: WebView answers `getAccessibilityClassName` itself.
        let class = self.char_seq(e.obj(n, self.node_class, &[])?)?;
        node.web = parent.is_some_and(|p| nodes[p].web) || class == "android.webkit.WebView";
        // A web page names its pictures `android.widget.Image`; Compose uses the names of the views.
        node.image = matches!(class.as_str(), "android.widget.ImageView" | "android.widget.ImageButton" | "android.widget.Image");
        let touchable = node.clickable || e.bool(n, self.node_long_clickable, &[])? || e.bool(n, self.node_scrollable, &[])?;
        let at = nodes.len();
        places.push(Place { parent, order: e.int(n, self.node_order, &[])?, touchable, bounds: node.bounds });
        nodes.push(node);
        if let Some(buttons) = &mut buttons
            && matches!(class.as_str(), "android.widget.Button" | "android.widget.ImageButton")
        {
            // Compose marks a button with an empty Button node inside the one that takes the touch.
            let mut it = Some(at);
            while let Some(i) = it.filter(|&i| !nodes[i].clickable) {
                it = places[i].parent;
            }
            if let Some(i) = it.filter(|i| !buttons.contains(i)) {
                buttons.push(i);
            }
        }
        let count = e.int(n, self.node_child_count, &[])?;
        for i in 0..count {
            e.frame(16, || -> JResult<()> {
                let c = e.obj(n, self.node_child, &[v_int(i)])?;
                if Env::is_null(c) {
                    return Ok(());
                }
                self.walk(c, Some(at), nodes, places, buttons.as_deref_mut())
            })?;
        }
        Ok(())
    }

    fn read(&self) -> JResult<(Vec<UiNode>, Vec<Place>)> {
        self.env.frame(64, || {
            let (mut nodes, mut places) = (Vec::new(), Vec::new());
            if let Some(root) = self.root()? {
                self.walk(root, None, &mut nodes, &mut places, None)?;
            }
            Ok((nodes, places))
        })
    }

    pub fn dump(&self) -> JResult<Vec<UiNode>> {
        let (mut nodes, places) = self.read()?;
        for (i, n) in nodes.iter_mut().enumerate() {
            n.covered = cover::over(&places, i).is_some();
        }
        Ok(nodes)
    }

    /// Width and height in px. Asked each time: unfolding a phone changes it.
    fn screen(&self) -> JResult<(i32, i32)> {
        let info = self.env.obj(self.displays, self.display_info, &[v_int(0)])?;
        if Env::is_null(info) {
            return Err("no display".into());
        }
        Ok((self.env.get_int(info, self.display_width), self.env.get_int(info, self.display_height)))
    }

    /// The dialog in front, if there is one: a window smaller than the screen that has a button.
    /// Drop-down lists are small windows too, but hold no buttons.
    pub fn alert(&self) -> JResult<Option<Alert>> {
        self.env.frame(64, || {
            let (mut nodes, mut places, mut buttons) = (Vec::new(), Vec::new(), Vec::new());
            let Some(root) = self.root()? else { return Ok(None) };
            self.walk(root, None, &mut nodes, &mut places, Some(&mut buttons))?;
            let Some(window) = nodes.first() else { return Ok(None) };
            let b = window.bounds;
            let area = (b.right - b.left) as i64 * (b.bottom - b.top) as i64;
            let (width, height) = self.screen()?;
            if buttons.is_empty() || area * 10 > width as i64 * height as i64 * 9 {
                return Ok(None);
            }
            let says = |n: &UiNode| if n.text.is_empty() { n.desc.clone() } else { n.text.clone() };
            let inside = |mut i: usize, of: usize| loop {
                match places[i].parent {
                    Some(p) if p == of => return true,
                    Some(p) => i = p,
                    None => return false,
                }
            };
            // Compose puts a button's words in a node of their own below it.
            let name = |i: usize| {
                let own = says(&nodes[i]);
                if !own.is_empty() {
                    return own;
                }
                (i + 1..nodes.len()).filter(|&k| inside(k, i)).map(|k| says(&nodes[k])).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
            };
            let texts: Vec<String> = (0..nodes.len())
                .filter(|&i| !nodes[i].text.is_empty() && !buttons.iter().any(|&b| b == i || inside(i, b)))
                .map(|i| nodes[i].text.clone())
                .collect();
            Ok(Some(Alert {
                title: nodes.iter().find(|n| n.id == "alertTitle").map(|n| n.text.clone()).or_else(|| texts.first().cloned()).unwrap_or_default(),
                buttons: buttons.iter().map(|&i| name(i)).collect(),
                package: window.package.clone(),
                places: buttons.iter().map(|&i| nodes[i].clone()).collect(),
                texts,
            }))
        })
    }

    /// The keyboard is a window of its own, so its coming and going is not in the tree. The screen
    /// under it only takes its place once it has slid all the way out.
    fn keyboard_up(&self) -> JResult<bool> {
        const TYPE_INPUT_METHOD: i32 = 2;
        let e = self.env;
        e.frame(32, || {
            let windows = e.obj(self.automation, self.get_windows, &[])?;
            for i in 0..e.int(windows, self.list_size, &[])? {
                let w = e.obj(windows, self.list_get, &[v_int(i)])?;
                if e.int(w, self.window_type, &[])? == TYPE_INPUT_METHOD {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    /// A hash of everything visible: what the screen says, where, and in what state.
    /// Equal signatures before and after an action mean the screen has not reacted yet.
    pub fn signature(&self) -> JResult<u64> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for n in self.read()?.0 {
            n.hash(&mut h);
        }
        self.keyboard_up()?.hash(&mut h);
        Ok(h.finish())
    }

    /// The focused input, waiting for one to appear (a field gets focus a moment after
    /// the screen that holds it opens).
    fn focused_input(&self) -> JResult<Option<Obj>> {
        let e = self.env;
        let Some(root) = self.root()? else { return Ok(None) };
        let f = e.obj(root, self.node_find_focus, &[v_int(FOCUS_INPUT)])?;
        Ok((!Env::is_null(f)).then_some(f))
    }

    /// The focused input as a node, or `None` when nothing has input focus.
    pub fn focused(&self) -> JResult<Option<UiNode>> {
        self.env.frame(16, || match self.focused_input()? {
            Some(f) => {
                let _ = self.env.bool(f, self.node_refresh, &[]);
                self.node(f).map(Some)
            }
            None => Ok(None),
        })
    }

    /// Package of the active window; empty while no window is active.
    pub fn package(&self) -> JResult<String> {
        self.env.frame(8, || match self.root()? {
            Some(root) => self.char_seq(self.env.obj(root, self.node_package, &[])?),
            None => Ok(String::new()),
        })
    }

    /// First node matching `pred`, or `None`. One in the open is preferred to a covered one:
    /// a popup often repeats a label of the screen behind it ("Next", "OK").
    pub fn find(&self, pred: &dyn Fn(&UiNode) -> bool) -> JResult<Option<UiNode>> {
        Ok(self.find_at(pred)?.map(|t| t.node))
    }

    /// `find`, for touching the node.
    ///
    /// Until a window that slides in has arrived, and for a moment after, Android reports all its
    /// nodes off by one fixed amount (80 px of 1080, for 0.4 s), so watching a node does not show
    /// it to be misplaced. What does is a view around it that is as wide or as tall as the screen
    /// and yet does not start at its edge. Not the window alone: that one is put right first.
    pub fn find_at(&self, pred: &dyn Fn(&UiNode) -> bool) -> JResult<Option<Target>> {
        let (nodes, places) = self.read()?;
        let open = |&i: &usize| cover::over(&places, i).is_none();
        let mut matches = (0..nodes.len()).filter(|&i| pred(&nodes[i]));
        let Some(first) = matches.next() else { return Ok(None) };
        let at = std::iter::once(first).chain(matches).find(open);
        let (width, height) = self.screen()?;
        let shifted = |b: Bounds| b.right - b.left == width && b.left != 0 || b.bottom - b.top == height && b.top != 0;
        let i = at.unwrap_or(first);
        Ok(Some(Target {
            at: i,
            node: UiNode { covered: at.is_none(), ..nodes[i].clone() },
            arrived: !std::iter::successors(places[i].parent, |&p| places[p].parent).any(|p| shifted(places[p].bounds)),
        }))
    }

    /// Where the node `find_at` found is now; `None` if it is no longer there. This asks the app:
    /// what a read returns comes from a cache, which may still hold where the node was before.
    pub fn place(&self, at: usize, node: &UiNode) -> JResult<Option<Bounds>> {
        self.env.frame(64, || {
            let Some(root) = self.root()? else { return Ok(None) };
            self.place_under(root, &mut { at }, node)
        })
    }

    /// Goes through the tree as `walk` does, down to node number `left`; sets that to `FOUND` there.
    fn place_under(&self, n: Obj, left: &mut usize, node: &UiNode) -> JResult<Option<Bounds>> {
        const FOUND: usize = usize::MAX;
        let e = self.env;
        if !e.bool(n, self.node_visible, &[])? {
            return Ok(None);
        }
        if *left == 0 {
            *left = FOUND;
            if !e.bool(n, self.node_refresh, &[])? {
                return Ok(None);
            }
            let now = self.node(n)?;
            return Ok((now.text == node.text && now.desc == node.desc && now.id == node.id).then_some(now.bounds));
        }
        *left -= 1;
        for i in 0..e.int(n, self.node_child_count, &[])? {
            let found = e.frame(16, || {
                let c = e.obj(n, self.node_child, &[v_int(i)])?;
                if Env::is_null(c) { Ok(None) } else { self.place_under(c, left, node) }
            })?;
            if *left == FOUND {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// Wait for the window animations to finish.
    pub fn finish_animations(&self) -> JResult<()> {
        match self.finish_animations {
            Some(m) => self.env.void(self.automation, m, &[v_bool(true)]),
            None => Ok(()),
        }
    }

    /// Drop what is remembered of the screen, so the next read asks the app.
    pub fn forget(&self) -> JResult<()> {
        let e = self.env;
        if let Some(m) = self.clear_cache {
            return e.bool(self.automation, m, &[]).map(|_| ());
        }
        // Before Android 14 setting the service info is what clears it.
        e.frame(4, || {
            let info = e.obj(self.automation, self.get_info, &[])?;
            e.void(self.automation, self.set_info, &[v_obj(info)])
        })
    }

    /// Wait until no accessibility event has arrived for `quiet_ms`, at most `max_ms`.
    /// `UiAutomation.waitForIdle` throws on the global timeout; that only means the screen
    /// kept moving (a spinner, a ticker), which is not an error for us.
    pub fn settle(&self, quiet_ms: i64, max_ms: i64) {
        let _ = self.env.void(self.automation, self.wait_for_idle, &[v_long(quiet_ms), v_long(max_ms)]);
    }

    fn now(&self) -> JResult<i64> {
        self.env.static_long(self.clock, self.uptime, &[])
    }

    /// Inject an event and return once the app has handled it, so the next read sees it.
    /// `wait`: let the window animations finish before the event goes in. The call without that
    /// choice also waits for the ones the event starts, half a second and more at every step.
    fn send(&self, event: Obj, wait: bool) -> JResult<bool> {
        match self.inject_now {
            Some(m) => self.env.bool(self.automation, m, &[v_obj(event), v_bool(true), v_bool(wait)]),
            None => self.env.bool(self.automation, self.inject, &[v_obj(event), v_bool(true)]),
        }
    }

    fn touch(&self, down: i64, action: i32, x: f32, y: f32, wait: bool) -> JResult<()> {
        let e = self.env;
        e.frame(4, || {
            let t = self.now()?;
            let ev = e.static_obj(
                self.motion_cls,
                self.motion_obtain,
                &[v_long(down), v_long(t), v_int(action), v_float(x), v_float(y), v_int(0)],
            )?;
            e.void(ev, self.motion_source, &[v_int(SOURCE_TOUCHSCREEN)])?;
            let ok = self.send(ev, wait)?;
            e.void(ev, self.motion_recycle, &[])?;
            if ok { Ok(()) } else { Err("touch was not injected".into()) }
        })
    }

    /// `wait` for window animations first, unless the place is known to be at rest.
    pub fn tap(&self, x: f32, y: f32, wait: bool) -> JResult<()> {
        let down = self.now()?;
        self.touch(down, ACTION_DOWN, x, y, wait)?;
        self.touch(down, ACTION_UP, x, y, false)
    }

    pub fn long_press(&self, x: f32, y: f32, ms: u64) -> JResult<()> {
        let down = self.now()?;
        self.touch(down, ACTION_DOWN, x, y, true)?;
        std::thread::sleep(Duration::from_millis(ms));
        self.touch(down, ACTION_UP, x, y, false)
    }

    /// `hold_ms` keeps the finger still before lifting, so a list does not fling on.
    pub fn swipe(&self, from: (f32, f32), to: (f32, f32), ms: i64, hold_ms: u64) -> JResult<()> {
        let down = self.now()?;
        self.touch(down, ACTION_DOWN, from.0, from.1, true)?;
        let steps = (ms / 8).max(2);
        for i in 1..=steps {
            let k = i as f32 / steps as f32;
            let (x, y) = (from.0 + (to.0 - from.0) * k, from.1 + (to.1 - from.1) * k);
            self.touch(down, ACTION_MOVE, x, y, false)?;
            std::thread::sleep(Duration::from_millis((ms / steps) as u64));
        }
        if hold_ms > 0 {
            std::thread::sleep(Duration::from_millis(hold_ms));
            self.touch(down, ACTION_MOVE, to.0, to.1, false)?;
        }
        self.touch(down, ACTION_UP, to.0, to.1, false)
    }

    /// Move the content by `amount` px (default: one page, 80% of the screen), in strokes that
    /// stay clear of the bars at the top and bottom. Each stroke rests before the lift, so
    /// nothing flings on, and makes up for the touch slop the list swallows.
    pub fn scroll(&self, down: bool, amount: Option<f32>) -> JResult<()> {
        let screen = self.read()?.0.first().map(|n| n.bounds).ok_or("no active window")?;
        let height = (screen.bottom - screen.top) as f32;
        let (x, middle) = ((screen.left + screen.right) as f32 / 2.0, screen.top as f32 + height / 2.0);
        let mut left = amount.unwrap_or(height * 0.8);
        while left >= 1.0 {
            let step = left.min(height * 0.4);
            let half = (step + self.slop) / 2.0 * if down { 1.0 } else { -1.0 };
            self.swipe((x, middle + half), (x, middle - half), 300, 100)?;
            left -= step;
        }
        Ok(())
    }

    pub fn key(&self, code: i32) -> JResult<()> {
        let e = self.env;
        let t = self.now()?;
        for action in [ACTION_DOWN, ACTION_UP] {
            e.frame(4, || {
                // KeyEvent(downTime, eventTime, action, code, repeat, metaState, deviceId, scancode, flags)
                let ev = e.new_object(
                    self.key_cls,
                    self.key_new,
                    &[v_long(t), v_long(t), v_int(action), v_int(code), v_int(0), v_int(0), v_int(-1), v_int(0), v_int(0)],
                )?;
                e.void(ev, self.key_source, &[v_int(SOURCE_KEYBOARD)])?;
                if self.send(ev, false)? {
                    Ok(())
                } else {
                    Err("key was not injected".to_string())
                }
            })?;
        }
        Ok(())
    }

    /// Replace the text of the focused input, or with `append` add to it. `ACTION_SET_TEXT` hands the string to the
    /// view directly, so Hangul needs no special keyboard (the same path Appium uses).
    pub fn set_text(&self, text: &str, append: bool, timeout: Duration) -> JResult<()> {
        let until = Instant::now() + timeout;
        loop {
            // While a screen opens, the focus may still be on something that takes no text.
            let missing = match self.offer_text(text, append)? {
                Offer::Taken => return Ok(()),
                Offer::Refused => "the focused input refused the text",
                Offer::NoInput => "no focused input",
            };
            if Instant::now() >= until {
                return Err(missing.into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn offer_text(&self, text: &str, append: bool) -> JResult<Offer> {
        let e = self.env;
        e.frame(16, || {
            let Some(focused) = self.focused_input()? else { return Ok(Offer::NoInput) };
            let _ = e.bool(focused, self.node_refresh, &[]);
            let mut full = String::new();
            if append {
                let hint = match self.node_hint_shown {
                    Some(m) => e.bool(focused, m, &[])?,
                    None => false,
                };
                if !hint {
                    full = self.char_seq(e.obj(focused, self.node_text, &[])?)?;
                }
                // A password field reports bullets; writing those back would change the password.
                if !full.is_empty() && e.bool(focused, self.node_password, &[])? {
                    return Err("cannot append to a password field that already has text; replace it".into());
                }
            }
            full.push_str(text);
            let args = e.new_object(self.bundle_cls, self.bundle_new, &[])?;
            let key = e.new_string("ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE")?;
            e.void(args, self.bundle_put, &[v_obj(key), v_obj(e.new_string(&full)?)])?;
            if e.bool(focused, self.node_perform, &[v_int(ACTION_SET_TEXT), v_obj(args)])? {
                Ok(Offer::Taken)
            } else {
                Ok(Offer::Refused)
            }
        })
    }
}
