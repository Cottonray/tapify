//! macOS: the AX API for reading and operating, CGEvents posted to the process for the rest.

use super::keys::Keys;
use super::{norm, Node, Rect};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType, NSRunningApplication, NSWorkspace};
use objc2_application_services::{AXCopyMultipleAttributeOptions, AXError, AXIsProcessTrusted, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{
    kCFRunLoopDefaultMode, CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFRunLoop, CFString, CFType, CGPoint, CGSize,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventType, CGMouseButton, CGPreflightScreenCaptureAccess, CGScrollEventUnit,
    CGWindowListCopyWindowInfo, CGWindowListOption,
};
use serde_json::{json, Value};
use std::ffi::{c_void, CStr};
use std::process::Command;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

pub type El = Option<CFRetained<AXUIElement>>;

/// The app in front, to give back to the user.
pub type Front = Option<u32>;

/// Read together for every element: one round trip to the app per element.
const READ: [&str; 15] = [
    "AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXValue", "AXIdentifier", "AXPlaceholderValue", "AXPosition", "AXSize", "AXEnabled",
    "AXFocused", "AXSelected", "AXTitleUIElement", "AXHelp", "AXChildren",
];
/// More than any window a person could use, and few enough to answer in seconds.
const MOST: usize = 20_000;

pub struct Os {
    read: CFRetained<CFArray<CFString>>,
    /// The one window ops are about, when one is chosen.
    pub only: Option<u32>,
}

/// What `AXUIElementCopyMultipleAttributeValues` gave for one element.
struct Attrs(CFRetained<CFArray<CFType>>);

impl Attrs {
    fn get(&self, name: &str) -> Option<CFRetained<CFType>> {
        self.0.get(READ.iter().position(|a| *a == name)?)
    }
    fn text(&self, name: &str) -> String {
        // Some apps wrap numbers in invisible direction marks.
        self.get(name).map(|v| text_of(&v).replace(['\u{200e}', '\u{200f}'], "")).unwrap_or_default()
    }
    fn flag(&self, name: &str) -> Option<bool> {
        self.get(name)?.downcast_ref::<CFBoolean>().map(|b| b.as_bool())
    }
    fn elements(&self, name: &str) -> Vec<CFRetained<AXUIElement>> {
        self.get(name).map(elements_of).unwrap_or_default()
    }
    fn bounds(&self) -> Rect {
        let (mut p, mut s) = (CGPoint { x: 0.0, y: 0.0 }, CGSize { width: 0.0, height: 0.0 });
        unpack(self.get("AXPosition"), AXValueType::CGPoint, &mut p);
        unpack(self.get("AXSize"), AXValueType::CGSize, &mut s);
        Rect {
            left: p.x.round() as i32,
            top: p.y.round() as i32,
            right: (p.x + s.width).round() as i32,
            bottom: (p.y + s.height).round() as i32,
        }
    }
}

/// Fills `out` from an AXValue; `T` must be the struct `kind` stands for.
fn unpack<T>(v: Option<CFRetained<CFType>>, kind: AXValueType, out: &mut T) {
    if let Some(v) = v.as_ref().and_then(|v| v.downcast_ref::<AXValue>()) {
        unsafe { v.value(kind, NonNull::from(out).cast::<c_void>()) };
    }
}

fn text_of(v: &CFType) -> String {
    if let Some(s) = v.downcast_ref::<CFString>() {
        s.to_string()
    } else if let Some(n) = v.downcast_ref::<CFNumber>() {
        n.as_f64().map(|n| n.to_string()).unwrap_or_default()
    } else if let Some(b) = v.downcast_ref::<CFBoolean>() {
        (b.as_bool() as u8).to_string()
    } else {
        String::new()
    }
}

fn elements_of(v: CFRetained<CFType>) -> Vec<CFRetained<AXUIElement>> {
    let Ok(a) = v.downcast::<CFArray>() else { return Vec::new() };
    // Every CFArray here holds CF objects, and each is checked before use.
    let a = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(a) };
    a.iter().filter_map(|e| e.downcast::<AXUIElement>().ok()).collect()
}

fn attr(el: &AXUIElement, name: &str) -> Result<Option<CFRetained<CFType>>> {
    let mut out: *const CFType = std::ptr::null();
    let e = unsafe { el.copy_attribute_value(&CFString::from_str(name), NonNull::from(&mut out)) };
    match e {
        AXError::Success => Ok(NonNull::new(out.cast_mut()).map(|p| unsafe { CFRetained::from_raw(p) })),
        AXError::APIDisabled => Err(anyhow!("{NOT_TRUSTED}")),
        AXError::CannotComplete => Err(anyhow!("the app does not answer")),
        _ => Ok(None),
    }
}

fn element(el: &AXUIElement, name: &str) -> Option<CFRetained<AXUIElement>> {
    attr(el, name).ok()??.downcast::<AXUIElement>().ok()
}

fn set(el: &AXUIElement, name: &str, value: &CFType) -> bool {
    unsafe { el.set_attribute_value(&CFString::from_str(name), value) == AXError::Success }
}

fn settable(el: &AXUIElement, name: &str) -> bool {
    let mut yes = 0u8;
    unsafe { el.is_attribute_settable(&CFString::from_str(name), NonNull::from(&mut yes)) == AXError::Success && yes != 0 }
}

fn actions(el: &AXUIElement) -> Vec<String> {
    let mut out: *const CFArray = std::ptr::null();
    if unsafe { el.copy_action_names(NonNull::from(&mut out)) } != AXError::Success {
        return Vec::new();
    }
    let Some(p) = NonNull::new(out.cast_mut()) else { return Vec::new() };
    let a = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(CFRetained::from_raw(p)) };
    a.iter().map(|s| text_of(&s)).collect()
}

/// An action that opens a menu or a modal panel answers only when that closes, so a timeout
/// after the app took the request is a delivery, not a failure.
fn perform(el: &AXUIElement, action: &str) -> Result<()> {
    unsafe { el.set_messaging_timeout(0.5) };
    let e = unsafe { el.perform_action(&CFString::from_str(action)) };
    unsafe { el.set_messaging_timeout(0.0) };
    match e {
        AXError::Success | AXError::CannotComplete => Ok(()),
        AXError::InvalidUIElement => bail!("the element is gone"),
        e => bail!("{action} failed ({})", e.0),
    }
}

const NOT_TRUSTED: &str = "macOS does not let this program control other apps: turn on the app that runs tapify (your terminal) \
in System Settings > Privacy & Security > Accessibility";

pub fn permissions() -> Value {
    json!({ "accessibility": unsafe { AXIsProcessTrusted() }, "screenRecording": CGPreflightScreenCaptureAccess() })
}

impl Os {
    pub fn new() -> Result<Os> {
        if !unsafe { AXIsProcessTrusted() } {
            bail!("{NOT_TRUSTED}");
        }
        let names: Vec<_> = READ.iter().map(|a| CFString::from_str(a)).collect();
        Ok(Os { read: CFArray::from_retained_objects(&names), only: None })
    }

    fn all_apps(&self) -> Vec<Retained<NSRunningApplication>> {
        // The list is only brought up to date by the run loop, which a command line never runs.
        CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.0, false);
        NSWorkspace::sharedWorkspace().runningApplications().to_vec()
    }

    /// Minimized windows can be read and operated as they are.
    pub fn lift(&self, _: u32) {}

    pub fn apps(&self) -> Result<Vec<Value>> {
        Ok(self
            .all_apps()
            .iter()
            .filter(|a| a.activationPolicy() == NSApplicationActivationPolicy::Regular)
            .map(|a| {
                json!({ "name": text(a.localizedName()), "id": text(a.bundleIdentifier()), "pid": a.processIdentifier(), "active": a.isActive() })
            })
            .collect())
    }

    /// By name, bundle id, path or pid. The name on disk counts too: the shown one is translated.
    pub fn running(&self, app: &str) -> Result<Option<u32>> {
        let pid: Option<i32> = app.parse().ok();
        let hits: Vec<_> = self
            .all_apps()
            .into_iter()
            .filter(|a| {
                let path = a.bundleURL().and_then(|u| u.path()).map(|p| p.to_string()).unwrap_or_default();
                let file = path.rsplit('/').next().unwrap_or("").trim_end_matches(".app");
                Some(a.processIdentifier()) == pid
                    || text(a.localizedName()).eq_ignore_ascii_case(app)
                    || text(a.bundleIdentifier()).eq_ignore_ascii_case(app)
                    || (!file.is_empty() && file.eq_ignore_ascii_case(app))
                    || (app.contains('/') && path == app.trim_end_matches('/'))
            })
            .collect();
        // Helpers can share an app's name; the app is the one with a Dock icon.
        let regular = hits.iter().find(|a| a.activationPolicy() == NSApplicationActivationPolicy::Regular);
        Ok(regular.or(hits.first()).map(|a| a.processIdentifier() as u32))
    }

    pub fn launch(&self, app: &str, args: &[String]) -> Result<u32> {
        // -g: behind the windows already there. -F: without the windows of last time.
        let mut c = Command::new("/usr/bin/open");
        c.args(["-g", "-F"]);
        let is_id = app.contains('.') && !app.contains(['/', ' ']) && !app.ends_with(".app");
        c.args([if is_id { "-b" } else { "-a" }, app]);
        if !args.is_empty() {
            c.arg("--args").args(args);
        }
        let out = c.output().context("running open")?;
        if !out.status.success() {
            bail!("cannot start {app}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(pid) = self.running(app)? {
                if !self.windows_of(pid).unwrap_or_default().is_empty() {
                    return Ok(pid);
                }
                // Some apps start with no window; what comes next can still use their menus.
                if Instant::now() + Duration::from_secs(25) > until && attr(&self.app(pid), "AXMenuBar").is_ok_and(|m| m.is_some()) {
                    return Ok(pid);
                }
            }
            if Instant::now() > until {
                bail!("{app} did not start in 30 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn terminate(&self, pid: u32, force: bool) -> Result<()> {
        if let Some(a) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid as i32) {
            if force { a.forceTerminate() } else { a.terminate() };
        }
        Ok(())
    }

    pub fn gone(&self, pid: u32) -> bool {
        !self.alive(pid)
    }

    pub fn alive(&self, pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    fn app(&self, pid: u32) -> CFRetained<AXUIElement> {
        let app = unsafe { AXUIElement::new_application(pid as i32) };
        unsafe { app.set_messaging_timeout(3.0) };
        app
    }

    /// The focused window first, then the others.
    fn windows_of(&self, pid: u32) -> Result<Vec<CFRetained<AXUIElement>>> {
        let app = self.app(pid);
        let mut all = attr(&app, "AXWindows")?.map(elements_of).unwrap_or_default();
        if let Some(f) = element(&app, "AXFocusedWindow") {
            all.retain(|w| *w != f);
            all.insert(0, f);
        }
        // While a modal window is up, nothing else in the app can be used.
        if let Some(m) = all.iter().find(|w| flag(w, "AXModal")) {
            return Ok(vec![m.clone()]);
        }
        if let Some(id) = self.only {
            all.retain(|w| window_number(w).is_ok_and(|n| n == id));
        }
        // Minimized windows can be used like any other; those the user would see go first.
        all.sort_by_key(|w| flag(w, "AXMinimized"));
        Ok(all)
    }

    pub fn windows(&self, pid: u32) -> Result<Vec<Value>> {
        Ok(self
            .windows_of(pid)?
            .iter()
            .filter_map(|w| Some((window_number(w).ok()?, flag(w, "AXMinimized"), self.attrs(w)?)))
            .map(|(id, minimized, a)| {
                let b = a.bounds();
                json!({ "id": id, "title": a.text("AXTitle"), "minimized": minimized, "bounds": { "left": b.left, "top": b.top, "right": b.right, "bottom": b.bottom } })
            })
            .collect())
    }

    fn attrs(&self, el: &AXUIElement) -> Option<Attrs> {
        let mut out: *const CFArray = std::ptr::null();
        let names: &CFArray = self.read.as_opaque();
        let e = unsafe { el.copy_multiple_attribute_values(names, AXCopyMultipleAttributeOptions(0), NonNull::from(&mut out)) };
        let p = NonNull::new(out.cast_mut()).filter(|_| e == AXError::Success)?;
        Some(Attrs(unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(CFRetained::from_raw(p)) }))
    }

    pub fn tree(&self, pid: u32) -> Result<Vec<Node<El>>> {
        if !self.alive(pid) {
            bail!("the app is not running any more");
        }
        let app = self.app(pid);
        // Electron builds its tree only when asked; every other app refuses this and is unchanged.
        set(&app, "AXManualAccessibility", CFBoolean::new(true));
        let mut out = Vec::new();
        for w in self.windows_of(pid)? {
            self.walk(w, None, 0, Rect::ALL, &mut out);
        }
        // Menus that are open but belong to no window.
        for m in attr(&app, "AXChildren")?.map(elements_of).unwrap_or_default() {
            if attr(&m, "AXRole").ok().flatten().is_some_and(|r| text_of(&r) == "AXMenu") {
                self.walk(m, None, 0, Rect::ALL, &mut out);
            }
        }
        Ok(out)
    }

    fn walk(&self, el: CFRetained<AXUIElement>, parent: Option<usize>, depth: usize, clip: Rect, out: &mut Vec<Node<El>>) {
        if depth > 120 || out.len() >= MOST {
            return;
        }
        let Some(a) = self.attrs(&el) else { return };
        let ax_role = a.text("AXRole");
        let role = role(&ax_role, &a.text("AXSubrole"));
        let bounds = a.bounds();
        // A menu hangs outside the window it was opened from.
        let clip = if role == "Menu" { Rect::ALL } else { clip };
        let shown = bounds.cut(clip);
        let editable = matches!(role, "TextField" | "SecureTextField" | "SearchField" | "TextView") || (role == "ComboBox");
        let mut name = a.text("AXTitle");
        if name.is_empty() {
            // The text beside a control that names it, as the app itself says.
            if let Some(l) = a.get("AXTitleUIElement").and_then(|v| v.downcast::<AXUIElement>().ok()) {
                name = ["AXTitle", "AXValue"].iter().filter_map(|n| attr(&l, n).ok()?).map(|v| text_of(&v)).find(|t| !t.is_empty()).unwrap_or_default();
            }
        }
        let value = a.text("AXValue");
        if name.is_empty() && role == "StaticText" {
            name.clone_from(&value);
        }
        if name.is_empty() {
            name = a.text("AXPlaceholderValue");
        }
        let desc = Some(a.text("AXDescription")).filter(|d| !d.is_empty()).unwrap_or_else(|| a.text("AXHelp"));
        let mut children = a.elements("AXChildren");
        // A sheet blocks the window it hangs from.
        if role == "Window" {
            let sheet = children.iter().find(|c| attr(c, "AXRole").ok().flatten().is_some_and(|r| text_of(&r) == "AXSheet")).cloned();
            children = sheet.map_or(children, |s| vec![s]);
        }
        let me = out.len();
        out.push(Node {
            el: Some(el),
            text: name,
            desc,
            value,
            id: a.text("AXIdentifier"),
            bounds,
            shown,
            depth,
            parent,
            enabled: a.flag("AXEnabled").unwrap_or(true),
            focused: a.flag("AXFocused").unwrap_or(false),
            selected: a.flag("AXSelected").unwrap_or(false),
            clickable: matches!(
                role,
                "Button" | "CheckBox" | "Switch" | "RadioButton" | "PopUpButton" | "MenuButton" | "MenuItem" | "Link" | "DisclosureTriangle" | "Tab"
            ),
            editable,
            scrolls: matches!(role, "ScrollView" | "WebView"),
            role: role.to_string(),
        });
        // Rows scrolled out of a long list are not worth a round trip each. A box without a
        // size is only a wrapper and says nothing about what is in it.
        if shown.is_empty() && !bounds.is_empty() {
            return;
        }
        let inner = if matches!(role, "ScrollView" | "Window" | "Sheet") && !shown.is_empty() { shown } else { clip };
        for c in children {
            self.walk(c, Some(me), depth + 1, inner, out);
        }
    }

    /// Operates the element without the pointer. `false` when it has no way to.
    pub fn press(&self, n: &Node<El>) -> Result<bool> {
        let Some(el) = &n.el else { return Ok(false) };
        if n.editable {
            return Ok(set(el, "AXFocused", CFBoolean::new(true)));
        }
        if matches!(n.role.as_str(), "Window" | "Sheet" | "ScrollView" | "WebView") {
            return Ok(false);
        }
        let can = actions(el);
        for a in ["AXPress", "AXPick", "AXConfirm"] {
            if can.iter().any(|c| c == a) {
                perform(el, a)?;
                return Ok(true);
            }
        }
        Ok(matches!(n.role.as_str(), "Row" | "Cell") && settable(el, "AXSelected") && set(el, "AXSelected", CFBoolean::new(true)))
    }

    pub fn show_menu(&self, n: &Node<El>) -> Result<bool> {
        let Some(el) = &n.el else { return Ok(false) };
        let can = actions(el).iter().any(|a| a == "AXShowMenu");
        if can {
            perform(el, "AXShowMenu")?;
        }
        Ok(can)
    }

    pub fn focus(&self, n: &Node<El>) -> Result<()> {
        if n.el.as_ref().is_some_and(|el| set(el, "AXFocused", CFBoolean::new(true))) { Ok(()) } else { bail!("the field does not take focus") }
    }

    /// `false` when the field does not take it, or holds something else afterwards.
    pub fn set_value(&self, n: &Node<El>, value: &str) -> Result<bool> {
        let Some(el) = &n.el else { return Ok(false) };
        if !settable(el, "AXValue") {
            return Ok(false);
        }
        // Focus first: many apps take in a new value only when the field ends editing.
        set(el, "AXFocused", CFBoolean::new(true));
        if !set(el, "AXValue", &CFString::from_str(value)) {
            return Ok(false);
        }
        // A password field reads back as dots.
        Ok(n.role == "SecureTextField" || attr(el, "AXValue")?.is_some_and(|v| text_of(&v) == value))
    }

    /// Types at the caret of a field, without the keyboard.
    pub fn insert(&self, n: &Node<El>, text: &str) -> Result<bool> {
        let Some(el) = &n.el else { return Ok(false) };
        if !settable(el, "AXSelectedText") {
            return Ok(false);
        }
        let before = attr(el, "AXValue")?.map(|v| text_of(&v));
        Ok(set(el, "AXSelectedText", &CFString::from_str(text)) && attr(el, "AXValue")?.map(|v| text_of(&v)) != before)
    }

    /// Lists only exist while they are open.
    pub fn choose(&self, _: &Node<El>, _: &str) -> Result<bool> {
        Ok(false)
    }

    pub fn open_choices(&self, n: &Node<El>) -> Result<()> {
        let Some(el) = &n.el else { bail!("no element") };
        if n.role != "ComboBox" {
            return perform(el, "AXPress");
        }
        let arrow = attr(el, "AXChildren")?.map(elements_of).unwrap_or_default().into_iter().find(|c| actions(c).iter().any(|a| a == "AXPress"));
        let arrow = arrow.ok_or_else(|| anyhow!("the combo box has no arrow"))?;
        perform(&arrow, "AXPress")
    }

    /// Choosing closes the list by itself; this is for when nothing was chosen.
    pub fn close_choices(&self, n: &Node<El>) -> Result<()> {
        let Some(el) = &n.el else { return Ok(()) };
        for m in attr(el, "AXChildren")?.map(elements_of).unwrap_or_default() {
            if attr(&m, "AXRole")?.is_some_and(|r| text_of(&r) == "AXMenu") {
                perform(&m, "AXCancel").ok();
            }
        }
        Ok(())
    }

    /// Makes the chosen window the one the app's keys and menus are about. It stays where it
    /// is among the windows on screen: setting AXMain would do this too, but raises it.
    pub fn aim(&self, pid: u32) -> Result<()> {
        let w = self.windows_of(pid)?.into_iter().next().ok_or_else(|| anyhow!("the window is gone"))?;
        let is_it = || element(&self.app(pid), "AXFocusedWindow").is_some_and(|f| f == w);
        if flag(&w, "AXMinimized") {
            if attr(&self.app(pid), "AXWindows")?.map(elements_of).is_some_and(|all| all.len() < 2) {
                return Ok(());
            }
            bail!("macOS gives keys and menus to an app's main window, which a minimized one cannot be while the app has others; restore it first");
        }
        Pointer::over(&w)?;
        let until = Instant::now() + Duration::from_millis(1000);
        while !is_it() {
            if Instant::now() > until {
                bail!("the window did not become the app's main one");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// A menu bar item can be pressed without opening the menus above it.
    pub fn menu(&self, pid: u32, path: &[String]) -> Result<()> {
        let mut at = element(&self.app(pid), "AXMenuBar").ok_or_else(|| anyhow!("the app has no menu bar"))?;
        for (i, name) in path.iter().enumerate() {
            let mut items = attr(&at, "AXChildren")?.map(elements_of).unwrap_or_default();
            if i > 0 {
                items = items.iter().filter_map(|m| attr(m, "AXChildren").ok()?).flat_map(elements_of).collect();
            }
            // "Save…" is written with one character; "..." is what people type.
            let plain = |s: &str| norm(&s.replace("...", "\u{2026}"));
            let title = |e: &AXUIElement| attr(e, "AXTitle").ok().flatten().map(|t| plain(&text_of(&t))).unwrap_or_default();
            let names: Vec<_> = items.iter().map(|e| title(e)).collect();
            let hit = names.iter().position(|t| *t == plain(name)).ok_or_else(|| {
                anyhow!("no menu item {name:?}; there are {}", names.iter().filter(|n| !n.is_empty()).cloned().collect::<Vec<_>>().join(", "))
            })?;
            at = items.swap_remove(hit);
        }
        if attr(&at, "AXEnabled")?.is_some_and(|e| text_of(&e) == "0") {
            bail!("menu item {:?} is disabled", path.last().map_or("", |s| s));
        }
        perform(&at, "AXPress")
    }

    /// Moves the scroll bar. `false` when the area has none, as web pages do not.
    pub fn scroll(&self, n: &Node<El>, dy: f64) -> Result<bool> {
        let Some(el) = &n.el else { return Ok(false) };
        let Some(bar) = element(el, "AXVerticalScrollBar").filter(|b| settable(b, "AXValue")) else { return Ok(false) };
        let inside = attr(el, "AXContents")?.map(elements_of).unwrap_or_default();
        let content = inside.iter().filter_map(|c| self.attrs(c)).map(|a| a.bounds()).map(|b| b.bottom - b.top).max().unwrap_or(0);
        let room = (content - (n.bounds.bottom - n.bounds.top)) as f64;
        let Some(at) = attr(&bar, "AXValue")?.and_then(|v| v.downcast_ref::<CFNumber>().and_then(|n| n.as_f64())) else { return Ok(false) };
        if room <= 0.0 {
            return Ok(false);
        }
        Ok(set(&bar, "AXValue", &CFNumber::new_f64((at + dy / room).clamp(0.0, 1.0))))
    }

    /// The windows on screen, front to back: id, process, place.
    pub fn order(&self) -> Vec<(u32, u32, Rect)> {
        let options = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
        let Some(all) = CGWindowListCopyWindowInfo(options, 0) else { return Vec::new() };
        let all = unsafe { CFRetained::cast_unchecked::<CFArray<CFDictionary<CFString, CFType>>>(all) };
        all.iter()
            .filter_map(|w| {
                let number = |d: &CFDictionary<CFString, CFType>, k: &str| d.get(&CFString::from_str(k))?.downcast_ref::<CFNumber>()?.as_f64();
                if number(&w, "kCGWindowLayer")? != 0.0 {
                    return None;
                }
                let b = w.get(&CFString::from_str("kCGWindowBounds"))?.downcast::<CFDictionary>().ok()?;
                let b = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(b) };
                let (x, y) = (number(&b, "X")? as i32, number(&b, "Y")? as i32);
                let place = Rect { left: x, top: y, right: x + number(&b, "Width")? as i32, bottom: y + number(&b, "Height")? as i32 };
                Some((number(&w, "kCGWindowNumber")? as u32, number(&w, "kCGWindowOwnerPID")? as u32, place))
            })
            .collect()
    }

    /// macOS raises a window when it opens a list in it or comes out of the Dock. The windows
    /// of other apps that it covers now, and did not before, go back on top of it.
    pub fn put_back(&self, before: &[(u32, u32, Rect)], pid: u32) {
        let now = self.order();
        let at = |order: &[(u32, u32, Rect)], id: u32| order.iter().position(|w| w.0 == id);
        let covered = |w: &&(u32, u32, Rect)| {
            w.1 != pid
                && at(&now, w.0).is_some_and(|i| {
                    let mine = |m: &(u32, u32, Rect)| m.1 == pid && !m.2.cut(w.2).is_empty() && at(before, m.0).is_none_or(|b| Some(b) > at(before, w.0));
                    now[..i].iter().any(mine)
                })
        };
        for w in before.iter().filter(covered).rev() {
            let windows = attr(&self.app(w.1), "AXWindows").ok().flatten().map(elements_of).unwrap_or_default();
            if let Some(el) = windows.iter().find(|e| window_number(e).is_ok_and(|n| n == w.0)) {
                perform(el, "AXRaise").ok();
            }
        }
    }

    pub fn front(&self) -> Front {
        self.all_apps();
        NSWorkspace::sharedWorkspace().frontmostApplication().map(|a| a.processIdentifier() as u32)
    }

    pub fn is_front(&self, pid: u32) -> bool {
        self.front() == Some(pid)
    }

    pub fn was(&self, f: Front, pid: u32) -> bool {
        f == Some(pid)
    }

    pub fn give_back(&self, f: Front) {
        if let Some(pid) = f {
            set(&self.app(pid), "AXFrontmost", CFBoolean::new(true));
        }
    }

    pub fn activate(&self, pid: u32) -> Result<()> {
        // macOS ignores activation asked for by a background program; accessibility may.
        set(&self.app(pid), "AXFrontmost", CFBoolean::new(true));
        if let Some(w) = self.windows_of(pid)?.first() {
            perform(w, "AXRaise").ok();
        }
        Ok(())
    }

    pub fn click(&self, w: &Node<El>, x: i32, y: i32, right: bool, count: u32) -> Result<()> {
        let (down, up, button) = if right {
            (CGEventType::RightMouseDown, CGEventType::RightMouseUp, CGMouseButton::Right)
        } else {
            (CGEventType::LeftMouseDown, CGEventType::LeftMouseUp, CGMouseButton::Left)
        };
        let p = Pointer::over(w.el.as_ref().ok_or_else(|| anyhow!("no window"))?)?;
        p.send(CGEventType::MouseMoved, (x, y), button, 0)?;
        for n in 1..=count.clamp(1, 3) {
            p.send(down, (x, y), button, n)?;
            p.send(up, (x, y), button, n)?;
        }
        Ok(())
    }

    pub fn drag(&self, w: &Node<El>, from: (i32, i32), to: (i32, i32)) -> Result<()> {
        let left = CGMouseButton::Left;
        let p = Pointer::over(w.el.as_ref().ok_or_else(|| anyhow!("no window"))?)?;
        p.send(CGEventType::MouseMoved, from, left, 0)?;
        p.send(CGEventType::LeftMouseDown, from, left, 1)?;
        for i in 1..=20 {
            p.send(CGEventType::LeftMouseDragged, (from.0 + (to.0 - from.0) * i / 20, from.1 + (to.1 - from.1) * i / 20), left, 1)?;
        }
        p.send(CGEventType::LeftMouseUp, to, left, 1)
    }

    pub fn wheel(&self, w: &Node<El>, x: i32, y: i32, dy: f64) -> Result<()> {
        let p = Pointer::over(w.el.as_ref().ok_or_else(|| anyhow!("no window"))?)?;
        let e = CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 1, -dy as i32, 0, 0).ok_or_else(|| anyhow!("CGEvent"))?;
        p.post(&e, (x, y))
    }

    /// Keys are posted to the process, never to whatever else might be in front.
    pub fn key(&self, pid: u32, k: &Keys, _: Option<&Node<El>>) -> Result<()> {
        let mut flags = CGEventFlags(0);
        for (on, f) in [
            (k.control, CGEventFlags::MaskControl),
            (k.shift, CGEventFlags::MaskShift),
            (k.alt, CGEventFlags::MaskAlternate),
            (k.meta, CGEventFlags::MaskCommand),
        ] {
            if on {
                flags |= f;
            }
        }
        for down in [true, false] {
            let e = CGEvent::new_keyboard_event(None, k.code, down);
            CGEvent::set_flags(e.as_deref(), flags);
            CGEvent::post_to_pid(pid as i32, e.as_deref());
        }
        Ok(())
    }

    pub fn type_text(&self, pid: u32, text: &str, field: Option<&Node<El>>) -> Result<()> {
        for c in text.chars() {
            if let Some(name) = match c {
                '\n' => Some("Enter"),
                '\t' => Some("Tab"),
                '\u{8}' => Some("Backspace"),
                _ => None,
            } {
                self.key(pid, &super::keys::parse(name)?, field)?;
                continue;
            }
            // The text goes with the event, so the keyboard layout and input method play no part.
            let mut units = [0u16; 2];
            let units = c.encode_utf16(&mut units);
            for down in [true, false] {
                let e = CGEvent::new_keyboard_event(None, 0, down);
                unsafe { CGEvent::keyboard_set_unicode_string(e.as_deref(), units.len() as _, units.as_ptr()) };
                CGEvent::set_flags(e.as_deref(), CGEventFlags(0));
                CGEvent::post_to_pid(pid as i32, e.as_deref());
            }
        }
        Ok(())
    }

    pub fn window(&self, pid: u32, r: &Value) -> Result<Value> {
        let app = self.app(pid);
        // A minimized window is not among the usable ones, but can be restored.
        let all = attr(&app, "AXWindows")?.map(elements_of).unwrap_or_default();
        let w = match self.only {
            Some(id) => all.iter().find(|w| window_number(w).is_ok_and(|n| n == id)).cloned(),
            None => element(&app, "AXFocusedWindow").or_else(|| all.first().cloned()),
        }
        .ok_or_else(|| anyhow!("no such window"))?;
        let pack = |kind, p: NonNull<c_void>| unsafe { AXValue::new(kind, p) }.ok_or_else(|| anyhow!("AXValueCreate"));
        let ok = match r["action"].as_str().unwrap_or_default() {
            "move" => {
                let (x, y) = super::point(r, "x", "y")?;
                let mut p = CGPoint { x: x as f64, y: y as f64 };
                set(&w, "AXPosition", &*pack(AXValueType::CGPoint, NonNull::from(&mut p).cast())?)
            }
            "resize" => {
                let (x, y) = super::point(r, "width", "height")?;
                let mut s = CGSize { width: x as f64, height: y as f64 };
                set(&w, "AXSize", &*pack(AXValueType::CGSize, NonNull::from(&mut s).cast())?)
            }
            "minimize" => set(&w, "AXMinimized", CFBoolean::new(true)),
            "restore" => set(&w, "AXMinimized", CFBoolean::new(false)),
            "close" => {
                let b = element(&w, "AXCloseButton").ok_or_else(|| anyhow!("the window has no close button"))?;
                perform(&b, "AXPress").is_ok()
            }
            "focus" => {
                set(&app, "AXFrontmost", CFBoolean::new(true));
                perform(&w, "AXRaise").is_ok()
            }
            other => bail!("window action is move, resize, minimize, restore, close or focus, not {other:?}"),
        };
        if ok { Ok(json!({})) } else { bail!("the window refused") }
    }

    /// The app's front window as PNG, also when others cover it or it is minimized.
    /// Also says where the window is. `width` is the most pixels it may be wide.
    pub fn window_id(&self, window: &Node<El>) -> Option<u32> {
        window_number(window.el.as_ref()?).ok()
    }

    pub fn screenshot(&self, pid: u32, width: Option<u32>) -> Result<(String, Rect)> {
        if !CGPreflightScreenCaptureAccess() {
            bail!("no screen recording permission: System Settings > Privacy & Security > Screen Recording");
        }
        let window = self.windows_of(pid)?.into_iter().next().ok_or_else(|| anyhow!("the app has no window"))?;
        let id = window_number(&window)?;
        let bounds = self.attrs(&window).ok_or_else(|| anyhow!("the window is gone"))?.bounds();
        let file = std::env::temp_dir().join(format!("tapify-{}-{id}.png", std::process::id()));
        let done = Command::new("/usr/sbin/screencapture").args(["-x", "-o", "-t", "png", "-l", &id.to_string()]).arg(&file).status();
        let mut png = std::fs::read(&file);
        // A PNG keeps its width at byte 16.
        let wide = |png: &[u8]| png.get(16..20).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        if let Some(w) = width.filter(|w| png.as_ref().is_ok_and(|p| wide(p) > *w)) {
            let scaled = Command::new("/usr/bin/sips").args(["--resampleWidth", &w.to_string()]).arg(&file).stdout(std::process::Stdio::null()).status();
            if scaled.is_ok_and(|s| s.success()) {
                png = std::fs::read(&file);
            }
        }
        std::fs::remove_file(&file).ok();
        if !done?.success() {
            bail!("screencapture failed");
        }
        Ok((base64::engine::general_purpose::STANDARD.encode(png.context("screencapture wrote nothing")?), bounds))
    }
}

fn flag(el: &AXUIElement, name: &str) -> bool {
    attr(el, name).ok().flatten().is_some_and(|v| v.downcast_ref::<CFBoolean>().is_some_and(|b| b.as_bool()))
}

fn text(s: Option<Retained<objc2_foundation::NSString>>) -> String {
    s.map(|s| s.to_string()).unwrap_or_default()
}

type SetField = unsafe extern "C-unwind" fn(&CGEvent, u32, i64);
type SetWindowLocation = unsafe extern "C-unwind" fn(&CGEvent, CGPoint);
type WindowOf = unsafe extern "C-unwind" fn(&AXUIElement, *mut u32) -> i32;

fn find(lib: &CStr, name: &CStr) -> Result<*mut c_void> {
    let lib = unsafe { libc::dlopen(lib.as_ptr(), libc::RTLD_LAZY) };
    let f = if lib.is_null() { lib } else { unsafe { libc::dlsym(lib, name.as_ptr()) } };
    if f.is_null() { Err(anyhow!("this macOS has no {}", name.to_string_lossy())) } else { Ok(f) }
}

/// The window server's number for a window accessibility gave.
fn window_number(w: &AXUIElement) -> Result<u32> {
    let services = c"/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices";
    let window_of = unsafe { std::mem::transmute::<*mut c_void, WindowOf>(find(services, c"_AXUIElementGetWindow")?) };
    let mut n = 0;
    if unsafe { window_of(w, &mut n) } != 0 {
        bail!("the window is gone");
    }
    Ok(n)
}

fn tell_active(pid: i32, window: u32) {
    let told = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::AppKitDefined, CGPoint { x: 0.0, y: 0.0 }, NSEventModifierFlags(0), 0.0, window as isize, None, 1, 0, 0,
    );
    CGEvent::post_to_pid(pid, told.and_then(|e| e.CGEvent()).as_deref());
}

/// Pointer events for one window, posted to its process. They carry the window's number and
/// the point inside it, so the app takes them as its own while the pointer stays where the
/// user has it. The three calls that takes are not in Apple's headers, so they are looked up.
struct Pointer {
    pid: i32,
    window: u32,
    origin: (i32, i32),
    group: i64,
    set_field: SetField,
    set_location: SetWindowLocation,
}

impl Pointer {
    fn over(el: &CFRetained<AXUIElement>) -> Result<Pointer> {
        let sky = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
        let (set_field, set_location) = unsafe {
            (
                std::mem::transmute::<*mut c_void, SetField>(find(sky, c"SLEventSetIntegerValueField")?),
                std::mem::transmute::<*mut c_void, SetWindowLocation>(find(sky, c"CGEventSetWindowLocation")?),
            )
        };
        let window = window_number(el)?;
        let mut pid = 0;
        if unsafe { el.pid(NonNull::from(&mut pid)) } != AXError::Success {
            bail!("the window is gone");
        }
        // Such a window drops them, and bringing it up would put it in front of the user.
        if flag(el, "AXMinimized") {
            bail!("macOS passes no clicks to a minimized window; restore it first");
        }
        // An app that is not active spends the first click on becoming that. So it is told it
        // is; what is in front on the screen does not change.
        tell_active(pid, window);
        std::thread::sleep(Duration::from_millis(30));
        let (mut at, mut origin) = (CGPoint { x: 0.0, y: 0.0 }, (0, 0));
        if let Some(v) = attr(el, "AXPosition")? {
            unpack(Some(v), AXValueType::CGPoint, &mut at);
            origin = (at.x.round() as i32, at.y.round() as i32);
        }
        let group = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |t| t.subsec_nanos() as i64);
        let p = Pointer { pid, window, origin, group, set_field, set_location };
        // Just outside the window's corner: it wakes the window and touches nothing in it.
        let corner = (p.origin.0 - 1, p.origin.1 - 1);
        p.send(CGEventType::LeftMouseDown, corner, CGMouseButton::Left, 1)?;
        p.send(CGEventType::LeftMouseUp, corner, CGMouseButton::Left, 1)?;
        Ok(p)
    }

    fn send(&self, kind: CGEventType, at: (i32, i32), button: CGMouseButton, clicks: u32) -> Result<()> {
        let e = CGEvent::new_mouse_event(None, kind, CGPoint { x: at.0 as f64, y: at.1 as f64 }, button).ok_or_else(|| anyhow!("CGEvent"))?;
        CGEvent::set_integer_value_field(Some(&e), CGEventField::MouseEventClickState, clicks as i64);
        let moved = kind == CGEventType::MouseMoved;
        CGEvent::set_integer_value_field(Some(&e), CGEventField::MouseEventNumber, if moved { 2 } else { 3 });
        CGEvent::set_integer_value_field(Some(&e), CGEventField::MouseEventSubtype, 3);
        self.post(&e, at)?;
        std::thread::sleep(Duration::from_millis(if moved { 30 } else { 10 }));
        Ok(())
    }

    fn post(&self, e: &CGEvent, at: (i32, i32)) -> Result<()> {
        let p = |x: i32, y: i32| CGPoint { x: x as f64, y: y as f64 };
        CGEvent::set_location(Some(e), p(at.0, at.1));
        unsafe { (self.set_location)(e, p(at.0 - self.origin.0, at.1 - self.origin.1)) };
        // 40 the process, 51 · 91 · 92 the window, 58 what belongs to one click.
        for (field, v) in [(40, self.pid as i64), (51, self.window as i64), (58, self.group), (91, self.window as i64), (92, self.window as i64)] {
            unsafe { (self.set_field)(e, field, v) };
        }
        CGEvent::post_to_pid(self.pid, Some(e));
        Ok(())
    }
}

fn role<'a>(role: &'a str, subrole: &str) -> &'a str {
    match (role, subrole) {
        (_, "AXSecureTextField") => "SecureTextField",
        (_, "AXSearchField") => "SearchField",
        (_, "AXSwitch") => "Switch",
        (_, "AXTabButton") => "Tab",
        ("AXTextArea", _) => "TextView",
        ("AXScrollArea", _) => "ScrollView",
        ("AXWebArea", _) => "WebView",
        _ => role.strip_prefix("AX").unwrap_or(role),
    }
}
