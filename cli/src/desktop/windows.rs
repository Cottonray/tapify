//! Windows: UI Automation for reading and operating, window messages for the rest.
//! `SendInput` is not used: it moves the user's pointer and types into whatever is in front.

use super::keys::Keys;
use super::{norm, Node, Rect};
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::ffi::c_void;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::core::{Interface, BOOL, BSTR, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Memory::{VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};
use windows::Win32::System::Ole::{SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound};
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::{VARIANT, VT_ARRAY, VT_BSTR, VT_I4};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, MapVirtualKeyW, SetKeyboardState, MAPVK_VK_TO_VSC};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::*;

/// An element and the id UI Automation compares elements by.
#[derive(Clone, Debug, Default)]
pub struct El(Option<IUIAutomationElement>, Vec<i32>);

impl PartialEq for El {
    fn eq(&self, o: &El) -> bool {
        self.1 == o.1 && !self.1.is_empty()
    }
}

/// UI Automation is free-threaded in the apartment `Os::new` sets up.
struct Send<T>(T);
unsafe impl<T> std::marker::Send for Send<T> {}

const EM_SETSEL: u32 = 0xb1;
const EM_REPLACESEL: u32 = 0xc2;

const PROPERTIES: [UIA_PROPERTY_ID; 21] = [
    UIA_RuntimeIdPropertyId,
    UIA_NamePropertyId,
    UIA_ControlTypePropertyId,
    UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId,
    UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId,
    UIA_HasKeyboardFocusPropertyId,
    UIA_HelpTextPropertyId,
    UIA_IsPasswordPropertyId,
    UIA_NativeWindowHandlePropertyId,
    UIA_ValueValuePropertyId,
    UIA_ValueIsReadOnlyPropertyId,
    UIA_IsValuePatternAvailablePropertyId,
    UIA_IsTogglePatternAvailablePropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId,
    UIA_IsInvokePatternAvailablePropertyId,
    UIA_ScrollVerticallyScrollablePropertyId,
    UIA_IsTextPatternAvailablePropertyId,
];

pub struct Os {
    uia: IUIAutomation,
    /// Everything `tree` needs of a whole window, from one call.
    cache: IUIAutomationCacheRequest,
    /// The same without what is off screen, which saves asking a long list about every row.
    on_screen: IUIAutomationCacheRequest,
    /// The one window ops are about, when one is chosen.
    pub only: Option<u32>,
}

/// The window in front, to give back to the user.
#[derive(Clone, Copy, PartialEq)]
pub struct Front(HWND);

pub fn permissions() -> Value {
    let mut session = 0;
    let _ = unsafe { windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(std::process::id(), &mut session) };
    json!({ "desktop": session != 0 && !top_windows().is_empty(), "session": session })
}

impl Os {
    pub fn new() -> Result<Os> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_ALL)?;
            if let Ok(u) = uia.cast::<IUIAutomation2>() {
                // Operating a control must not bring its window forward.
                u.SetAutoSetFocus(false)?;
                u.SetConnectionTimeout(3000)?;
                u.SetTransactionTimeout(20_000)?;
            }
            let request = |filter: &IUIAutomationCondition| -> Result<IUIAutomationCacheRequest> {
                let cache = uia.CreateCacheRequest()?;
                for p in PROPERTIES {
                    cache.AddProperty(p)?;
                }
                cache.SetTreeScope(TreeScope_Subtree)?;
                cache.SetTreeFilter(filter)?;
                Ok(cache)
            };
            let controls = uia.ControlViewCondition()?;
            let seen = uia.CreatePropertyCondition(UIA_IsOffscreenPropertyId, &VARIANT::from(false))?;
            let (cache, on_screen) = (request(&controls)?, request(&uia.CreateAndCondition(&controls, &seen)?)?);
            Ok(Os { uia, cache, on_screen, only: None })
        }
    }

    /// Makes the app's minimized windows usable for as long as the result lives.
    pub fn lift(&self, pid: u32) -> Lift {
        Lift::new(self.windows_of(pid))
    }

    /// Messages name their window, so nothing has to be turned to it first.
    pub fn aim(&self, _: u32) -> Result<()> {
        Ok(())
    }

    /// The app's windows, or the chosen one with the dialogs and lists it opened.
    fn windows_of(&self, pid: u32) -> Vec<HWND> {
        let mut all = windows_of(pid);
        if let Some(id) = self.only {
            // Up from owner to owner: the chosen window may itself be a dialog of another.
            // Open menus often belong to no window, and an app has one open at a time.
            let within = |w: HWND| std::iter::successors(Some(w), |w| unsafe { GetWindow(*w, GW_OWNER) }.ok()).any(|w| number(w) == id);
            all.retain(|w| within(*w) || title(*w).is_empty());
        }
        all
    }

    pub fn apps(&self) -> Result<Vec<Value>> {
        let front = pid_of(unsafe { GetForegroundWindow() });
        let mut seen = Vec::new();
        for w in top_windows().into_iter().filter(|w| !title(*w).is_empty()) {
            let pid = owner(w);
            if !seen.iter().any(|v: &Value| v["pid"] == pid) {
                seen.push(json!({ "name": name_of(pid), "id": exe(pid), "pid": pid, "title": title(w), "active": pid == front }));
            }
        }
        Ok(seen)
    }

    /// By program name (with or without .exe), path, pid, or package of a Store app.
    pub fn running(&self, app: &str) -> Result<Option<u32>> {
        if let Ok(pid) = app.parse::<u32>() {
            return Ok(self.alive(pid).then_some(pid));
        }
        let want = app.trim_end_matches(".exe").to_lowercase();
        let package = app.split_once('_').map(|(p, _)| p.to_lowercase());
        Ok(top_windows().into_iter().map(owner).find(|pid| {
            let exe = exe(*pid).to_lowercase();
            let is = |w: &str| exe.trim_end_matches(".exe") == w || name_of(*pid).to_lowercase() == w;
            is(&want) || package.as_ref().is_some_and(|p| app.contains('!') && exe.contains(&format!("{p}_")))
        }))
    }

    pub fn launch(&self, app: &str, args: &[String]) -> Result<u32> {
        let before = top_windows();
        let file = if app.contains('!') { format!("shell:AppsFolder\\{app}") } else { app.to_string() };
        let line = args.iter().map(|a| quoted(a)).collect::<Vec<_>>().join(" ");
        let (file, line) = (HSTRING::from(file), HSTRING::from(line));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOCLOSEPROCESS,
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(line.as_ptr()),
            nShow: SW_SHOWNOACTIVATE.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info) }.map_err(|e| anyhow!("cannot start {app}: {}", e.message()))?;
        let mut started = 0;
        if !info.hProcess.is_invalid() {
            started = unsafe { GetProcessId(info.hProcess) };
            let _ = unsafe { CloseHandle(info.hProcess) };
        }
        // Some programs only hand over to one they start, or to one already running. Other
        // apps may be opening windows at the same time, so a stranger's window is a last resort.
        let until = Instant::now() + Duration::from_secs(30);
        let mut other = None;
        loop {
            let new: Vec<HWND> = top_windows().into_iter().filter(|w| !before.contains(w) && !title(*w).is_empty()).collect();
            if let Some(pid) = self.running(app)?.filter(|p| new.iter().any(|w| owner(*w) == *p)) {
                return Ok(pid);
            }
            if let Some(w) = new.iter().find(|w| started != 0 && descends(owner(**w), started)) {
                return Ok(owner(*w));
            }
            if let Some(w) = new.first() {
                let since = *other.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(4) {
                    return Ok(owner(*w));
                }
            }
            if Instant::now() > until {
                bail!("{app} showed no window in 30 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn terminate(&self, pid: u32, force: bool) -> Result<()> {
        if force {
            unsafe {
                let p = OpenProcess(PROCESS_TERMINATE, false, pid)?;
                let done = TerminateProcess(p, 1);
                CloseHandle(p)?;
                return Ok(done?);
            }
        }
        for w in windows_of(pid) {
            unsafe { PostMessageW(Some(w), WM_CLOSE, WPARAM(0), LPARAM(0)) }.ok();
        }
        Ok(())
    }

    /// Windows keeps a Store app's process around after its window has closed.
    pub fn gone(&self, pid: u32) -> bool {
        !self.alive(pid) || (exe(pid).contains("SystemApps") || exe(pid).contains("WindowsApps") || exe(pid).contains("ImmersiveControlPanel")) && windows_of(pid).is_empty()
    }

    pub fn alive(&self, pid: u32) -> bool {
        unsafe {
            let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
            let mut code = 0;
            let running = GetExitCodeProcess(p, &mut code).is_ok() && code == 259;
            let _ = CloseHandle(p);
            running
        }
    }

    pub fn windows(&self, pid: u32) -> Result<Vec<Value>> {
        Ok(windows_of(pid)
            .into_iter()
            .map(|w| {
                let b = bounds(w);
                json!({ "id": number(w), "title": title(w), "minimized": minimized(w), "bounds": { "left": b.left, "top": b.top, "right": b.right, "bottom": b.bottom } })
            })
            .collect())
    }

    pub fn tree(&self, pid: u32) -> Result<Vec<Node<El>>> {
        if !self.alive(pid) {
            bail!("the app is not running any more");
        }
        let mut out = Vec::new();
        for w in self.windows_of(pid) {
            // A dialog disables the window it belongs to, and nothing in there can be used.
            if !unsafe { windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(w) }.as_bool() {
                continue;
            }
            // A window can close between being listed and being read.
            let cache = if away(w) { &self.cache } else { &self.on_screen };
            if let Ok(e) = unsafe { self.uia.ElementFromHandleBuildCache(w, cache) } {
let first = out.len();
                walk(e, None, 0, if away(w) { bounds(w) } else { Rect::ALL }, away(w), &mut out);
                if out[first].role == "Menu" && out.len() == first + 1 {
                    self.menu_items(w, first, &mut out);
                }
            }
        }
        Ok(out)
    }

    /// WinForms menus tell UI Automation about their first item only, and only below the item
    /// that opened them. The older interface has them all.
    fn menu_items(&self, w: HWND, menu: usize, out: &mut Vec<Node<El>>) {
        let mut root: *mut c_void = std::ptr::null_mut();
        let got = unsafe { AccessibleObjectFromWindow(w, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut root) };
        if got.is_err() || root.is_null() {
            return;
        }
        let root = unsafe { IAccessible::from_raw(root) };
        let mut items = vec![VARIANT::default(); unsafe { root.accChildCount() }.unwrap_or(0).clamp(0, 500) as usize];
        let mut n = 0;
        if items.is_empty() || unsafe { AccessibleChildren(&root, 0, &mut items, &mut n) }.is_err() {
            return;
        }
        for item in items {
            let Some(item) = windows::Win32::System::Com::IDispatch::try_from(&item).ok().and_then(|d| d.cast::<IAccessible>().ok()) else { continue };
            if let Ok(e) = unsafe { self.uia.ElementFromIAccessibleBuildCache(&item, 0, &self.cache) } {
                walk(e, Some(menu), 1, Rect::ALL, false, out);
            }
        }
    }

    /// Operates the element without the pointer. `false` when it has no way to.
    pub fn press(&self, n: &Node<El>) -> Result<bool> {
        let Some(e) = &n.el.0 else { return Ok(false) };
        // Focus would bring the window forward; what is typed next is sent to the field itself.
        if n.editable && !matches!(n.role.as_str(), "ComboBox" | "DatePicker") {
            return Ok(true);
        }
        if matches!(n.role.as_str(), "Window" | "ScrollView" | "Table" | "Outline" | "Menu" | "DatePicker" | "Other") {
            return Ok(false);
        }
        // A native button tells its owner it was clicked. Invoke does the same but holds the
        // app until the click is dealt with, and a dialog opened by it could not be read.
        if let Some(w) = handle(n).filter(|w| n.role == "Button" && class(*w).to_lowercase().contains("button")) {
            let id = unsafe { GetDlgCtrlID(w) } as u16 as usize;
            post(unsafe { GetParent(w) }?, WM_COMMAND, id, w.0 as isize)?;
            return Ok(true);
        }
        if n.role == "Row" && self.choose_row(n, e)? {
            return Ok(true);
        }
        // A tab chosen through UI Automation shows as chosen, but its owner is not told and
        // shows the old page. The arrows of an up-down control do nothing at all when invoked.
        if matches!(n.role.as_str(), "Tab" | "Button")
            && handle(n).is_none()
            && let Some(w) = self.around(e).filter(|w| ["systabcontrol32", "updown32"].iter().any(|c| class(*w).to_lowercase().contains(c)))
        {
            let (x, y) = n.shown.center();
            post(w, WM_LBUTTONDOWN, 1, client(w, x, y))?;
            post(w, WM_LBUTTONUP, 0, client(w, x, y))?;
            return Ok(true);
        }
        match self.operate(n, e.clone()) {
            // A native list refuses when its window is not in front.
            Err(_) if n.role == "Row" => Ok(self.select_quietly(n)),
            Err(_) if n.role == "StaticText" => Ok(false), // the row it is in may do
            done => done,
        }
    }

    fn operate(&self, n: &Node<El>, e: IUIAutomationElement) -> Result<bool> {
        unsafe {
            if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                return deliver(move || p.Invoke());
            }
            if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
                return deliver(move || p.Toggle());
            }
            if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) {
                return deliver(move || p.Select());
            }
            if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) {
                let open = p.CurrentExpandCollapseState()? == ExpandCollapseState_Expanded;
                return deliver(move || if open { p.Collapse() } else { p.Expand() });
            }
            if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId) {
                if n.role != "StaticText" && !p.CurrentDefaultAction()?.is_empty() {
                    return deliver(move || p.DoDefaultAction());
                }
            }
        }
        Ok(false)
    }

    /// A row of a native list view, chosen through the older interface, which does not need the
    /// window in front. It counts rows from 1.
    fn select_quietly(&self, n: &Node<El>) -> bool {
        let Some(row) = n.id.strip_prefix("ListViewItem-").and_then(|i| i.parse::<i32>().ok()) else { return false };
        let Some(w) = n.el.0.as_ref().and_then(|e| self.around(e)) else { return false };
        let mut list: *mut c_void = std::ptr::null_mut();
        let got = unsafe { AccessibleObjectFromWindow(w, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut list) };
        if got.is_err() || list.is_null() {
            return false;
        }
        let list = unsafe { IAccessible::from_raw(list) };
        unsafe { list.accSelect(SELFLAG_TAKESELECTION as i32, &VARIANT::from(row + 1)) }.is_ok()
    }

    /// The window of the control an element is a part of.
    fn around(&self, e: &IUIAutomationElement) -> Option<HWND> {
        let w = unsafe { self.uia.ControlViewWalker().ok()?.GetParentElement(e).ok()?.CurrentNativeWindowHandle() }.ok()?;
        (!w.is_invalid()).then_some(w)
    }

    /// A row of a native list box, chosen the way the box itself would: Select changes the
    /// box but does not always tell its owner.
    fn choose_row(&self, n: &Node<El>, e: &IUIAutomationElement) -> Result<bool> {
        let Some(w) = self.around(e).filter(|w| class(*w).to_lowercase().contains("listbox")) else { return Ok(false) };
        const MANY: u32 = 0x808; // LBS_MULTIPLESEL | LBS_EXTENDEDSEL
        if unsafe { GetWindowLongW(w, GWL_STYLE) } as u32 & MANY != 0 {
            return Ok(false);
        }
        let (x, y) = ((n.shown.left + n.shown.right) / 2, (n.shown.top + n.shown.bottom) / 2);
        let i = send(w, LB_ITEMFROMPOINT, 0, client(w, x, y));
        if i < 0 || i >> 16 != 0 {
            return Ok(false);
        }
        send(w, LB_SETCURSEL, i as usize, 0);
        let id = unsafe { GetDlgCtrlID(w) } as u16 as usize;
        post(unsafe { GetParent(w) }?, WM_COMMAND, ((LBN_SELCHANGE as usize) << 16) | id, w.0 as isize)?;
        Ok(true)
    }

    pub fn show_menu(&self, _: &Node<El>) -> Result<bool> {
        Ok(false)
    }

    /// `false` when the field does not take it, or holds something else afterwards.
    pub fn set_value(&self, n: &Node<El>, value: &str) -> Result<bool> {
        if let Some(w) = handle(n).filter(|_| n.role == "DatePicker") {
            return date::set(w, value).map(|_| true);
        }
        let Some(e) = &n.el.0 else { return Ok(false) };
        unsafe {
            let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) else { return Ok(false) };
            if p.SetValue(&BSTR::from(value)).is_err() {
                return Ok(false);
            }
            if let Some(w) = edit(n) {
                let end = value.encode_utf16().count();
                send(w, EM_SETSEL, end, end as isize); // what is typed next goes at the end
            }
            Ok(n.role == "SecureTextField" || same_text(&p.CurrentValue()?.to_string(), value))
        }
    }

    /// Types at the caret of a native edit box, or at the end of any other field.
    pub fn insert(&self, n: &Node<El>, text: &str) -> Result<bool> {
        if let Some(w) = edit(n) {
            let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
            send(w, EM_REPLACESEL, 1, units.as_ptr() as isize);
            return Ok(true);
        }
        let Some(e) = &n.el.0 else { return Ok(false) };
        let Ok(p) = (unsafe { e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }) else { return Ok(false) };
        self.set_value(n, &format!("{}{text}", unsafe { p.CurrentValue() }?))
    }

    pub fn focus(&self, _: &Node<El>) -> Result<()> {
        Ok(())
    }

    /// Chooses from a closed list, which most combo boxes allow.
    pub fn choose(&self, n: &Node<El>, want: &str) -> Result<bool> {
        let Some(e) = &n.el.0 else { return Ok(false) };
        if let Some(w) = handle(n).filter(|w| class(*w).to_lowercase().contains("combobox")) {
            let name: Vec<u16> = want.encode_utf16().chain([0]).collect();
            let i = send(w, CB_FINDSTRINGEXACT, usize::MAX, name.as_ptr() as isize);
            if i < 0 {
                bail!("no option {want:?}");
            }
            send(w, CB_SETCURSEL, i as usize, 0);
            // The box says nothing when a program changes it, so its owner is told here.
            let id = unsafe { GetDlgCtrlID(w) } as u16 as usize;
            let parent = unsafe { GetParent(w) }?;
            for note in [CBN_SELENDOK, CBN_SELCHANGE] {
                send(parent, WM_COMMAND, ((note as usize) << 16) | id, w.0 as isize);
            }
            return Ok(true);
        }
        unsafe {
            let named = self.uia.CreatePropertyCondition(UIA_NamePropertyId, &VARIANT::from(BSTR::from(want)))?;
            let Ok(item) = e.FindFirst(TreeScope_Descendants, &named) else { return Ok(false) };
            let Ok(p) = item.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) else { return Ok(false) };
            Ok(p.Select().is_ok() && e.GetCurrentPropertyValue(UIA_ValueValuePropertyId).is_ok_and(|v| norm(&text(&v)) == want))
        }
    }

    pub fn open_choices(&self, n: &Node<El>) -> Result<()> {
        let e = n.el.0.clone().ok_or_else(|| anyhow!("no element"))?;
        let p = unsafe { e.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) };
        let p = p.map_err(|_| anyhow!("the list does not open"))?;
        deliver(move || unsafe { p.Expand() }).map(|_| ())
    }

    pub fn close_choices(&self, n: &Node<El>) -> Result<()> {
        if let Some(Ok(p)) = n.el.0.as_ref().map(|e| unsafe { e.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) }) {
            let _ = unsafe { p.Collapse() };
        }
        Ok(())
    }

    /// A classic menu is asked for its command directly and never opens. Other menus are
    /// opened one level at a time.
    pub fn menu(&self, pid: u32, path: &[String]) -> Result<()> {
        let plain = |s: &str| norm(&s.split('\t').next().unwrap_or("").replace('&', "").replace('\u{2026}', "..."));
        let same = |have: &str, want: &str| plain(have) == plain(want) || super::without_key(&plain(have)) == Some(&plain(want));
        for w in self.windows_of(pid) {
            let mut menu = unsafe { GetMenu(w) };
            if menu.is_invalid() {
                continue;
            }
            for (level, want) in path.iter().enumerate() {
                let items = 0..unsafe { GetMenuItemCount(Some(menu)) }.max(0) as u32;
                let hit = items.clone().find(|i| {
                    let mut s = [0u16; 256];
                    let n = unsafe { GetMenuStringW(menu, *i, Some(&mut s), MF_BYPOSITION) };
                    same(&String::from_utf16_lossy(&s[..n as usize]), want)
                });
                let i = hit.ok_or_else(|| anyhow!("no menu item {want:?}"))?;
                if level + 1 == path.len() {
                    let id = unsafe { GetMenuItemID(menu, i as i32) };
                    if unsafe { GetMenuState(menu, i, MF_BYPOSITION) } & (MF_DISABLED.0 | MF_GRAYED.0) != 0 {
                        bail!("menu item {want:?} is disabled");
                    }
                    unsafe { PostMessageW(Some(w), WM_COMMAND, WPARAM(id as usize), LPARAM(0)) }?;
                    return Ok(());
                }
                menu = unsafe { GetSubMenu(menu, i as i32) };
                // Apps enable and disable their items when the menu is about to show.
                send(w, WM_INITMENUPOPUP, menu.0 as usize, i as isize);
            }
        }
        for (level, want) in path.iter().enumerate() {
            let until = Instant::now() + Duration::from_secs(2);
            loop {
                let t = self.tree(pid)?;
                // Below the bar, only an open menu counts; it can be a child of another window.
                let fits = |n: &&Node<El>| n.role == "MenuItem" && same(&n.text, want);
                if let Some(n) = t.iter().find(fits) {
                    if !n.enabled {
                        bail!("menu item {want:?} is disabled");
                    }
                    let e = n.el.0.clone().ok_or_else(|| anyhow!("no element"))?;
                    match unsafe { e.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) } {
                        Ok(p) if level + 1 < path.len() => deliver(move || unsafe { p.Expand() })?,
                        _ => self.press(n)?,
                    };
                    break;
                }
                if Instant::now() > until {
                    bail!("no menu item {want:?}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(())
    }

    pub fn scroll(&self, n: &Node<El>, dy: f64) -> Result<bool> {
        let Some(e) = &n.el.0 else { return Ok(false) };
        unsafe {
            let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId) else { return Ok(false) };
            let (at, seen) = (p.CurrentVerticalScrollPercent()?, p.CurrentVerticalViewSize()?);
            if at < 0.0 || seen <= 0.0 || seen >= 100.0 {
                return Ok(false);
            }
            // The view size is the share of the content one screenful is.
            let page = (n.bounds.bottom - n.bounds.top).max(1) as f64;
            let step = dy / page * seen / (100.0 - seen) * 100.0;
            let to = (at + step).clamp(0.0, 100.0);
            Ok(p.SetScrollPercent(-1.0, to).is_ok() && (to == at || p.CurrentVerticalScrollPercent()? != at))
        }
    }

    /// Messages and UI Automation leave the order of windows alone.
    pub fn order(&self) {}
    pub fn put_back(&self, _: &(), _: u32) {}

    pub fn front(&self) -> Front {
        Front(unsafe { GetForegroundWindow() })
    }

    pub fn is_front(&self, pid: u32) -> bool {
        pid_of(unsafe { GetForegroundWindow() }) == pid
    }

    pub fn was(&self, f: Front, pid: u32) -> bool {
        pid_of(f.0) == pid
    }

    pub fn give_back(&self, f: Front) {
        bring_forward(f.0);
    }

    pub fn activate(&self, pid: u32) -> Result<()> {
        let w = *self.windows_of(pid).first().ok_or_else(|| anyhow!("the app has no window"))?;
        if minimized(w) {
            let _ = unsafe { ShowWindow(w, SW_RESTORE) };
        }
        bring_forward(w);
        if self.is_front(pid) { Ok(()) } else { bail!("Windows kept another window in front") }
    }

    pub fn click(&self, w: &Node<El>, x: i32, y: i32, right: bool, count: u32) -> Result<()> {
        let (to, at) = target(top_of(w)?, x, y);
        let (down, double, release, held) = if right {
            (WM_RBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONUP, 2)
        } else {
            (WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONUP, 1)
        };
        post(to, WM_MOUSEMOVE, 0, at)?;
        for n in 1..=count.clamp(1, 3) {
            post(to, if n == 2 { double } else { down }, held, at)?;
            post(to, release, 0, at)?;
        }
        Ok(())
    }

    pub fn drag(&self, w: &Node<El>, from: (i32, i32), to: (i32, i32)) -> Result<()> {
        let (window, at) = target(top_of(w)?, from.0, from.1);
        post(window, WM_MOUSEMOVE, 0, at)?;
        post(window, WM_LBUTTONDOWN, 1, at)?;
        for i in 1..=20 {
            std::thread::sleep(Duration::from_millis(10));
            let p = client(window, from.0 + (to.0 - from.0) * i / 20, from.1 + (to.1 - from.1) * i / 20);
            post(window, WM_MOUSEMOVE, 1, p)?;
        }
        post(window, WM_LBUTTONUP, 0, client(window, to.0, to.1))
    }

    pub fn wheel(&self, w: &Node<El>, x: i32, y: i32, dy: f64) -> Result<()> {
        let (to, _) = target(top_of(w)?, x, y);
        // One notch is 120 and scrolls about 100 px.
        let mut left = -dy * 1.2;
        while left.abs() >= 1.0 {
            let turn = left.clamp(-120.0, 120.0);
            post(to, WM_MOUSEWHEEL, (turn as i16 as u16 as usize) << 16, pack(x, y))?;
            left -= turn;
        }
        Ok(())
    }

    pub fn key(&self, pid: u32, k: &Keys, field: Option<&Node<El>>) -> Result<()> {
        let w = key_target(self.windows_of(pid), field)?;
        let thread = unsafe { GetWindowThreadProcessId(w, None) };
        let me = unsafe { GetCurrentThreadId() };
        let mods: Vec<u16> = [(k.control, 0x11), (k.shift, 0x10), (k.alt, 0x12)].iter().filter(|(on, _)| *on).map(|(_, v)| *v).collect();
        if k.meta {
            bail!("shortcuts with the Windows key belong to Windows, not to an app");
        }
        // Apps ask for the state of Control and Shift, not for messages about them. Sharing
        // the app's input state lets it be set there, and only there.
        let shared = !mods.is_empty() && unsafe { AttachThreadInput(me, thread, true) }.as_bool();
        let mut before = [0u8; 256];
        if shared {
            unsafe { GetKeyboardState(&mut before) }?;
            let mut held = before;
            for m in &mods {
                held[*m as usize] = 0x80;
                held[match m { 0x11 => 0xa2, 0x10 => 0xa0, _ => 0xa4 }] = 0x80;
            }
            unsafe { SetKeyboardState(&held) }?;
        }
        let scan = unsafe { MapVirtualKeyW(k.code as u32, MAPVK_VK_TO_VSC) } as isize;
        let extended = matches!(k.code, 0x21..=0x28 | 0x2e) as isize;
        let alt = (k.alt as isize) << 29;
        let (down, up) = if k.alt && !k.control { (WM_SYSKEYDOWN, WM_SYSKEYUP) } else { (WM_KEYDOWN, WM_KEYUP) };
        let sent = post(w, down, k.code as usize, 1 | (scan << 16) | (extended << 24) | alt)
            .and_then(|_| post(w, up, k.code as usize, 1 | (scan << 16) | (extended << 24) | alt | (3 << 30)));
        if shared {
            // Until the app has taken the key from its queue.
            send(w, WM_NULL, 0, 0);
            std::thread::sleep(Duration::from_millis(50));
            unsafe {
                let _ = SetKeyboardState(&before);
                let _ = AttachThreadInput(me, thread, false);
            }
        }
        sent
    }

    pub fn type_text(&self, pid: u32, text: &str, field: Option<&Node<El>>) -> Result<()> {
        let w = key_target(self.windows_of(pid), field)?;
        for u in text.encode_utf16() {
            post(w, WM_CHAR, if u == 10 { 13 } else { u as usize }, 1)?;
        }
        Ok(())
    }

    pub fn window(&self, pid: u32, r: &Value) -> Result<Value> {
        let w = self.windows_of(pid).into_iter().find(|w| self.only.is_none_or(|id| number(*w) == id)).ok_or_else(|| anyhow!("no such window"))?;
        let keep = SWP_NOACTIVATE | SWP_NOZORDER;
        unsafe {
            match r["action"].as_str().unwrap_or_default() {
                "move" => {
                    let (x, y) = super::point(r, "x", "y")?;
                    SetWindowPos(w, None, x, y, 0, 0, keep | SWP_NOSIZE)?;
                }
                "resize" => {
                    let (x, y) = super::point(r, "width", "height")?;
                    SetWindowPos(w, None, 0, 0, x, y, keep | SWP_NOMOVE)?;
                }
                "minimize" => {
                    let _ = ShowWindow(w, SW_SHOWMINNOACTIVE);
                }
                "restore" => {
                    let _ = ShowWindow(w, SW_SHOWNOACTIVATE);
                }
                "close" => PostMessageW(Some(w), WM_CLOSE, WPARAM(0), LPARAM(0))?,
                "focus" => bring_forward(w),
                other => bail!("window action is move, resize, minimize, restore, close or focus, not {other:?}"),
            }
        }
        Ok(json!({}))
    }

    /// The app's front window as PNG, drawn by the app itself, so also when others cover it.
    /// Also says where the window is. `width` is the most pixels it may be wide.
    pub fn window_id(&self, window: &Node<El>) -> Option<u32> {
        handle(window).map(number)
    }

    pub fn screenshot(&self, pid: u32, width: Option<u32>) -> Result<(String, Rect)> {
        let window = *self.windows_of(pid).first().ok_or_else(|| anyhow!("the app has no window"))?;
        let b = bounds(window);
        let (w, h) = (b.right - b.left, b.bottom - b.top);
        if w <= 0 || h <= 0 {
            bail!("the window has no size");
        }
        let mut px = vec![0u8; w as usize * h as usize * 4];
        let drawn = unsafe {
            let screen = GetWindowDC(Some(window));
            let dc = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(dc, bitmap.into());
            const RENDER_FULL_CONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
            let mut ok = PrintWindow(window, dc, RENDER_FULL_CONTENT).as_bool();
            SelectObject(dc, old);
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            ok &= GetDIBits(dc, bitmap, 0, h as u32, Some(px.as_mut_ptr().cast::<c_void>()), &mut info, DIB_RGB_COLORS) == h;
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            ReleaseDC(Some(window), screen);
            ok
        };
        if !drawn {
            bail!("the window could not be drawn");
        }
        // Shrunk by a whole number, each pixel the average of those it stands for.
        let (w, h) = (w as usize, h as usize);
        let n = width.map_or(1, |most| w.div_ceil(most.max(1) as usize)).min(h);
        let (wide, high) = (w / n, h / n);
        let mut rgb = Vec::with_capacity(wide * high * 3);
        for (y, x) in (0..high).flat_map(|y| (0..wide).map(move |x| (y, x))) {
            for c in [2, 1, 0] {
                let sum: usize = (0..n).flat_map(|dy| (0..n).map(move |dx| (dy, dx))).map(|(dy, dx)| px[((y * n + dy) * w + x * n + dx) * 4 + c] as usize).sum();
                rgb.push((sum / (n * n)) as u8);
            }
        }
        let mut out = Vec::new();
        let mut png = png::Encoder::new(&mut out, wide as u32, high as u32);
        png.set_color(png::ColorType::Rgb);
        png.write_header()?.write_image_data(&rgb)?;
        Ok((base64::engine::general_purpose::STANDARD.encode(out), b))
    }
}

/// Runs a call into the app. One that opens a dialog may return only when that closes, so
/// after a second it counts as delivered.
fn deliver(call: impl FnOnce() -> windows::core::Result<()> + 'static) -> Result<bool> {
    let call = Send(call);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let call = call;
        let _ = tx.send((call.0)());
    });
    match rx.recv_timeout(Duration::from_secs(1)) {
        Ok(Err(e)) => bail!("the control refused: {}", e.message()),
        _ => Ok(true),
    }
}

fn walk(e: IUIAutomationElement, parent: Option<usize>, depth: usize, clip: Rect, low: bool, out: &mut Vec<Node<El>>) {
    if depth > 120 {
        return;
    }
    let get = |p| unsafe { e.GetCachedPropertyValue(p) }.unwrap_or_default();
    let on = |p| bool::try_from(&get(p)).unwrap_or(false);
    let mut role = unsafe { e.CachedControlType() }.map_or("Other", role);
    let picker = unsafe { e.CachedNativeWindowHandle() }.ok().filter(|w| !w.is_invalid() && role != "Window" && class(*w).to_lowercase().contains("sysdatetimepick32"));
    if picker.is_some() {
        role = "DatePicker";
    }
    let password = unsafe { e.CachedIsPassword() }.is_ok_and(|b| b.as_bool());
    let scrolls = on(UIA_ScrollVerticallyScrollablePropertyId);
    let editable = match role {
        "TextField" | "ComboBox" => !on(UIA_ValueIsReadOnlyPropertyId),
        "DatePicker" => true,
        "TextView" => on(UIA_IsTextPatternAvailablePropertyId) && !on(UIA_ValueIsReadOnlyPropertyId),
        _ => false,
    };
    let r = unsafe { e.CachedBoundingRectangle() }.unwrap_or_default();
    let bounds = Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
    // In a window kept away from the screen everything is off screen, so there only the
    // geometry says what a list has scrolled out of sight.
    let shown = if !low && unsafe { e.CachedIsOffscreen() }.is_ok_and(|b| b.as_bool()) { Rect::default() } else { bounds.cut(clip) };
    let toggles = on(UIA_IsTogglePatternAvailablePropertyId);
    let mut value = text(&get(UIA_ValueValuePropertyId));
    if toggles {
        value = i32::try_from(&get(UIA_ToggleToggleStatePropertyId)).unwrap_or(0).to_string();
    }
    if let Some(w) = picker {
        value = date::get(w).unwrap_or_default();
    }
    let s = |b: windows::core::Result<BSTR>| b.unwrap_or_default().to_string();
    let me = out.len();
    out.push(Node {
        text: s(unsafe { e.CachedName() }),
        desc: s(unsafe { e.CachedHelpText() }),
        // A control without a name of its own goes by its window handle, which is another number every time.
        id: {
            let id = s(unsafe { e.CachedAutomationId() });
            let handle = unsafe { e.CachedNativeWindowHandle() }.map_or(0, |h| h.0 as isize);
            if handle != 0 && id == handle.to_string() { String::new() } else { id }
        },
        value,
        bounds,
        shown,
        depth,
        parent,
        enabled: unsafe { e.CachedIsEnabled() }.is_ok_and(|b| b.as_bool()),
        focused: unsafe { e.CachedHasKeyboardFocus() }.is_ok_and(|b| b.as_bool()),
        selected: on(UIA_SelectionItemIsSelectedPropertyId),
        clickable: matches!(role, "Link" | "ComboBox" | "DatePicker")
            || toggles
            || on(UIA_IsInvokePatternAvailablePropertyId)
            || on(UIA_IsSelectionItemPatternAvailablePropertyId),
        editable,
        scrolls,
        role: if password { "SecureTextField" } else { role }.to_string(),
        el: El(Some(e.clone()), ints(&get(UIA_RuntimeIdPropertyId))),
    });
    let clip = if (scrolls || role == "List") && !shown.is_empty() { shown } else { clip };
    if let Ok(all) = unsafe { e.GetCachedChildren() } {
        for i in 0..unsafe { all.Length() }.unwrap_or(0) {
            if let Ok(c) = unsafe { all.GetElement(i) } {
                walk(c, Some(me), depth + 1, clip, low, out);
            }
        }
    }
}

fn text(v: &VARIANT) -> String {
    let v = unsafe { &v.Anonymous.Anonymous };
    if v.vt == VT_BSTR { unsafe { v.Anonymous.bstrVal.to_string() } } else { String::new() }
}

/// The numbers of an array VARIANT, which is what a runtime id is.
fn ints(v: &VARIANT) -> Vec<i32> {
    unsafe {
        let v = &v.Anonymous.Anonymous;
        if v.vt.0 != VT_ARRAY.0 | VT_I4.0 {
            return Vec::new();
        }
        let a = v.Anonymous.parray;
        let (Ok(from), Ok(to)) = (SafeArrayGetLBound(a, 1), SafeArrayGetUBound(a, 1)) else { return Vec::new() };
        (from..=to)
            .map(|i| {
                let mut n = 0i32;
                let _ = SafeArrayGetElement(a, &i, (&raw mut n).cast());
                n
            })
            .collect()
    }
}

#[allow(non_upper_case_globals)]
fn role(t: UIA_CONTROLTYPE_ID) -> &'static str {
    match t {
        UIA_ButtonControlTypeId | UIA_SplitButtonControlTypeId => "Button",
        UIA_CheckBoxControlTypeId => "CheckBox",
        UIA_RadioButtonControlTypeId => "RadioButton",
        UIA_ComboBoxControlTypeId => "ComboBox",
        UIA_EditControlTypeId => "TextField",
        UIA_DocumentControlTypeId => "TextView",
        UIA_TextControlTypeId => "StaticText",
        UIA_HyperlinkControlTypeId => "Link",
        UIA_ImageControlTypeId => "Image",
        UIA_MenuControlTypeId => "Menu",
        UIA_MenuBarControlTypeId => "MenuBar",
        UIA_MenuItemControlTypeId => "MenuItem",
        UIA_ListControlTypeId => "List",
        UIA_ListItemControlTypeId | UIA_DataItemControlTypeId | UIA_TreeItemControlTypeId => "Row",
        UIA_TreeControlTypeId => "Outline",
        UIA_TableControlTypeId | UIA_DataGridControlTypeId => "Table",
        UIA_TabControlTypeId => "TabGroup",
        UIA_TabItemControlTypeId => "Tab",
        UIA_WindowControlTypeId => "Window",
        UIA_PaneControlTypeId | UIA_GroupControlTypeId => "Group",
        UIA_ScrollBarControlTypeId => "ScrollBar",
        UIA_ThumbControlTypeId => "ValueIndicator",
        UIA_SliderControlTypeId => "Slider",
        UIA_SpinnerControlTypeId => "Incrementor",
        UIA_ProgressBarControlTypeId => "ProgressIndicator",
        UIA_ToolBarControlTypeId => "Toolbar",
        UIA_TitleBarControlTypeId => "TitleBar",
        UIA_StatusBarControlTypeId => "StatusBar",
        UIA_HeaderItemControlTypeId => "Header",
        _ => "Other",
    }
}

/// Line ends come back as the field stores them.
fn same_text(a: &str, b: &str) -> bool {
    let plain = |s: &str| s.replace("\r\n", "\n").replace('\r', "\n");
    plain(a).trim_end_matches('\n') == plain(b).trim_end_matches('\n')
}

// ── windows ──

/// Visible top-level windows, front to back.
fn top_windows() -> Vec<HWND> {
    unsafe extern "system" fn each(w: HWND, out: LPARAM) -> BOOL {
        let out = unsafe { &mut *(out.0 as *mut Vec<HWND>) };
        let mut cloaked = 0u32;
        // Store apps that are suspended keep a window that is visible in name only.
        let _ = unsafe { DwmGetWindowAttribute(w, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4) };
        if unsafe { IsWindowVisible(w) }.as_bool() && cloaked == 0 {
            out.push(w);
        }
        BOOL(1)
    }
    let mut out: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&raw mut out as isize)) };
    out
}

/// Those of one app that hold something, the usable ones first.
fn windows_of(pid: u32) -> Vec<HWND> {
    let mut all: Vec<HWND> = top_windows().into_iter().filter(|w| owner(*w) == pid && !bounds(*w).is_empty()).collect();
    all.sort_by_key(|w| (minimized(*w), title(*w).is_empty() && class(*w) != "#32768"));
    all
}

/// Handles fit in 32 bits, also in 64-bit programs.
fn number(w: HWND) -> u32 {
    w.0 as usize as u32
}

fn pid_of(w: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(w, Some(&mut pid)) };
    pid
}

/// The process a window is about: a Store app's frame belongs to a host, its content to the app.
fn owner(w: HWND) -> u32 {
    if class(w) != "ApplicationFrameWindow" {
        return pid_of(w);
    }
    let core = HSTRING::from("Windows.UI.Core.CoreWindow");
    unsafe { FindWindowExW(Some(w), None, &core, PCWSTR::null()) }.map_or_else(|_| pid_of(w), pid_of)
}

fn class(w: HWND) -> String {
    let mut s = [0u16; 128];
    let n = unsafe { GetClassNameW(w, &mut s) };
    String::from_utf16_lossy(&s[..n.max(0) as usize])
}

fn title(w: HWND) -> String {
    let mut s = [0u16; 512];
    let n = unsafe { GetWindowTextW(w, &mut s) };
    String::from_utf16_lossy(&s[..n.max(0) as usize])
}

fn minimized(w: HWND) -> bool {
    unsafe { IsIconic(w) }.as_bool()
}

fn bounds(w: HWND) -> Rect {
    let mut r = RECT::default();
    let _ = unsafe { GetWindowRect(w, &mut r) };
    Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

fn exe(pid: u32) -> String {
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let (mut s, mut n) = ([0u16; 1024], 1024);
        let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(s.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(p);
        if ok { String::from_utf16_lossy(&s[..n as usize]) } else { String::new() }
    }
}

fn name_of(pid: u32) -> String {
    let path = exe(pid);
    let file = path.rsplit('\\').next().unwrap_or("");
    file.strip_suffix(".exe").or(file.strip_suffix(".EXE")).unwrap_or(file).to_string()
}

/// Whether `pid` is `from` or was started by it, also when those in between are gone.
fn descends(mut pid: u32, from: u32) -> bool {
    let mut parents = std::collections::HashMap::new();
    unsafe {
        let Ok(all) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return pid == from };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(all, &mut e).is_ok();
        while more {
            parents.insert(e.th32ProcessID, e.th32ParentProcessID);
            more = Process32NextW(all, &mut e).is_ok();
        }
        let _ = CloseHandle(all);
    }
    for _ in 0..8 {
        if pid == from {
            return true;
        }
        let Some(p) = parents.get(&pid) else { return false };
        pid = *p;
    }
    false
}

/// One argument as `CommandLineToArgvW` reads it back.
fn quoted(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '"']) {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in a.chars() {
        if c == '"' {
            out.push_str(&"\\".repeat(slashes + 1));
        }
        slashes = if c == '\\' { slashes + 1 } else { 0 };
        out.push(c);
    }
    out.push_str(&"\\".repeat(slashes));
    out.push('"');
    out
}

/// Windows lets only the app in front hand that place on, so its input state is shared for
/// the moment of asking.
fn bring_forward(w: HWND) {
    unsafe {
        let front = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let me = GetCurrentThreadId();
        let shared = front != 0 && AttachThreadInput(me, front, true).as_bool();
        let _ = SetForegroundWindow(w);
        if shared {
            let _ = AttachThreadInput(me, front, false);
        }
    }
}

// ── messages ──

fn send(w: HWND, msg: u32, a: usize, b: isize) -> i32 {
    let mut answer = 0usize;
    unsafe { SendMessageTimeoutW(w, msg, WPARAM(a), LPARAM(b), SMTO_ABORTIFHUNG, 2000, Some(&mut answer)) };
    answer as i32
}

fn post(w: HWND, msg: u32, a: usize, b: isize) -> Result<()> {
    unsafe { PostMessageW(Some(w), msg, WPARAM(a), LPARAM(b)) }.map_err(|e| anyhow!("the window took no message: {}", e.message()))
}

fn pack(x: i32, y: i32) -> isize {
    (((y as u16 as u32) << 16) | x as u16 as u32) as i32 as isize
}

fn client(w: HWND, x: i32, y: i32) -> isize {
    let mut p = POINT { x, y };
    let _ = unsafe { ScreenToClient(w, &mut p) };
    pack(p.x, p.y)
}

/// The innermost window a click at a screen point reaches, and the point as that window counts it.
/// Some windows let clicks through to what lies behind: a tab control beside its tabs, a frame, a label.
fn target(top: HWND, x: i32, y: i32) -> (HWND, isize) {
    let mut w = top;
    'down: loop {
        let mut c = unsafe { GetWindow(w, GW_CHILD) };
        while let Ok(child) = c {
            let usable = unsafe { IsWindowVisible(child).as_bool() && windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(child).as_bool() };
            let through = || unsafe { GetWindowLongW(child, GWL_EXSTYLE) } as u32 & WS_EX_TRANSPARENT.0 != 0 || send(child, WM_NCHITTEST, 0, pack(x, y)) == HTTRANSPARENT;
            if usable && bounds(child).has(x, y) && !through() {
                w = child;
                continue 'down;
            }
            c = unsafe { GetWindow(child, GW_HWNDNEXT) };
        }
        return (w, client(w, x, y));
    }
}

/// The native date and time picker. UI Automation knows neither what it holds nor how to
/// change it, and its messages take a pointer into the app's own memory.
mod date {
    use super::*;
    use windows::Win32::Foundation::{HANDLE, SYSTEMTIME};

    const GET: u32 = 0x1001; // DTM_GETSYSTEMTIME
    const SET: u32 = 0x1002; // DTM_SETSYSTEMTIME
    const SHOW_NONE: u32 = 2; // DTS_SHOWNONE
    const TIME: u32 = 8; // the bit DTS_TIMEFORMAT adds to DTS_UPDOWN

    /// A scrap of the app's memory, for the length of a message.
    struct Scrap(HANDLE, *mut c_void);

    impl Scrap {
        fn new(w: HWND) -> Result<Scrap> {
            unsafe {
                let access = PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_QUERY_LIMITED_INFORMATION;
                let p = OpenProcess(access, false, pid_of(w))?;
                let at = VirtualAllocEx(p, None, 256, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
                if at.is_null() {
                    let _ = CloseHandle(p);
                    bail!("the app gave no memory");
                }
                Ok(Scrap(p, at))
            }
        }
        fn write(&self, b: &[u8]) -> Result<()> {
            Ok(unsafe { WriteProcessMemory(self.0, self.1, b.as_ptr().cast(), b.len(), None) }?)
        }
    }

    impl Drop for Scrap {
        fn drop(&mut self) {
            unsafe {
                let _ = VirtualFreeEx(self.0, self.1, 0, MEM_RELEASE);
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn style(w: HWND) -> u32 {
        unsafe { GetWindowLongW(w, GWL_STYLE) as u32 }
    }

    fn read(w: HWND, scrap: &Scrap) -> Result<Option<SYSTEMTIME>> {
        let mut t = SYSTEMTIME::default();
        if send(w, GET, 0, scrap.1 as isize) != 0 {
            return Ok(None); // an optional date that is not ticked
        }
        unsafe { ReadProcessMemory(scrap.0, scrap.1, (&raw mut t).cast(), size_of::<SYSTEMTIME>(), None) }?;
        Ok(Some(t))
    }

    fn text(w: HWND, t: &SYSTEMTIME) -> String {
        if style(w) & TIME != 0 {
            format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond)
        } else {
            format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay)
        }
    }

    /// `2027-01-04`, `09:30:00`, or nothing.
    pub fn get(w: HWND) -> Result<String> {
        Ok(read(w, &Scrap::new(w)?)?.map(|t| text(w, &t)).unwrap_or_default())
    }

    /// The numbers of `2027-01-04` or `09:30`.
    pub fn parse(value: &str, time: bool) -> Option<[u16; 3]> {
        let mut n: Vec<u16> = value.trim().split(if time { ':' } else { '-' }).map(|s| s.parse().ok()).collect::<Option<_>>()?;
        if time && n.len() == 2 {
            n.push(0);
        }
        n.try_into().ok()
    }

    pub fn set(w: HWND, value: &str) -> Result<()> {
        let scrap = Scrap::new(w)?;
        let time = style(w) & TIME != 0;
        let was = read(w, &scrap)?;
        let mut size = RECT::default();
        unsafe { GetClientRect(w, &mut size) }?;
        let click = |x: i32| {
            let at = pack(x, size.bottom / 2);
            send(w, WM_LBUTTONDOWN, 1, at);
            send(w, WM_LBUTTONUP, 0, at);
        };
        let tick = || click(size.bottom / 2); // the box an optional date starts with
        if value.trim().is_empty() {
            if style(w) & SHOW_NONE == 0 {
                bail!("this date cannot be empty");
            }
            if was.is_some() {
                tick();
            }
            return if read(w, &scrap)?.is_none() { Ok(()) } else { Err(anyhow!("the date did not clear")) };
        }
        let [a, b, c] = parse(value, time).ok_or_else(|| anyhow!("write it as {}, not {value:?}", if time { "09:30:00" } else { "2027-01-04" }))?;
        let mut t = was.unwrap_or(SYSTEMTIME { wYear: 2000, wMonth: 1, wDay: 1, ..Default::default() });
        if time { (t.wHour, t.wMinute, t.wSecond) = (a, b, c) } else { (t.wYear, t.wMonth, t.wDay) = (a, b, c) }
        let put = || -> Result<()> {
            scrap.write(unsafe { std::slice::from_raw_parts((&raw const t).cast::<u8>(), size_of::<SYSTEMTIME>()) })?;
            if send(w, SET, 0, scrap.1 as isize) == 0 {
                bail!("the control takes no {value:?}: there is no such date, or it is out of its range");
            }
            Ok(())
        };
        if was.is_none() {
            tick();
        }
        put()?;
        // It says nothing when a program changes it, and Windows lets no other program say it.
        // So one part of it goes a step away and back by arrow keys, which it does tell its owner.
        // A step can cost a day (31 January, a month up) or be out of range: then the next part.
        let want = text(w, &t);
        let now = || Ok::<_, anyhow::Error>(read(w, &scrap)?.map(|t| text(w, &t)).unwrap_or_default());
        let key = |k| {
            send(w, WM_KEYDOWN, k, 1);
            send(w, WM_KEYUP, k, 1);
        };
        const UP: usize = 0x26;
        const RIGHT: usize = 0x27;
        const DOWN: usize = 0x28;
        for (away, back) in [(UP, DOWN), (DOWN, UP)] {
            for part in 0..3 {
                // Arrows go to the part that was clicked. Being set may turn it back to the first.
                click(size.bottom + 4);
                (0..part).for_each(|_| key(RIGHT));
                key(away);
                let moved = now()? != want;
                key(back);
                if moved && now()? == want {
                    return Ok(());
                }
                put()?;
            }
        }
        bail!("the date is {want} now, but the app was not told")
    }
}

fn handle(n: &Node<El>) -> Option<HWND> {
    let h = unsafe { n.el.0.as_ref()?.CachedNativeWindowHandle() }.ok()?;
    (!h.is_invalid()).then_some(h)
}

fn top_of(w: &Node<El>) -> Result<HWND> {
    handle(w).ok_or_else(|| anyhow!("the window is gone"))
}

/// The window of a native edit box, which takes text by message.
fn edit(n: &Node<El>) -> Option<HWND> {
    handle(n).filter(|w| {
        let c = class(*w).to_lowercase();
        c == "edit" || c.contains(".edit.") || c.contains("richedit")
    })
}

/// Where keys go: the field in use, else what had focus in the app, else its window.
fn key_target(windows: Vec<HWND>, field: Option<&Node<El>>) -> Result<HWND> {
    if let Some(w) = field.and_then(handle) {
        return Ok(w);
    }
    let w = *windows.first().ok_or_else(|| anyhow!("the app has no window"))?;
    let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    let _ = unsafe { GetGUIThreadInfo(GetWindowThreadProcessId(w, None), &mut info) };
    let here = !info.hwndFocus.is_invalid() && unsafe { GetAncestor(info.hwndFocus, GA_ROOT) } == w;
    Ok(if !here { w } else { info.hwndFocus })
}

/// How far left of the screens a minimized window is laid out while an op works in it.
const AWAY: i32 = 25_000;

fn away(w: HWND) -> bool {
    bounds(w).right < -AWAY / 2 && !minimized(w)
}

/// Windows folds a minimized window up: its menus and lists are gone and nothing in it has a
/// place. So for the length of one op it is laid out where no screen reaches, without
/// becoming active, and then minimized again with its old place restored.
pub struct Lift(Vec<(HWND, WINDOWPLACEMENT)>);

impl Lift {
    fn new(windows: Vec<HWND>) -> Lift {
        let mut lifted = Vec::new();
        for w in windows.into_iter().filter(|w| minimized(*w)) {
            let mut was = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if unsafe { GetWindowPlacement(w, &mut was) }.is_err() {
                continue;
            }
            let mut there = was;
            there.rcNormalPosition.left -= AWAY;
            there.rcNormalPosition.right -= AWAY;
            there.showCmd = SW_SHOWNOACTIVATE.0 as u32;
            if unsafe { SetWindowPlacement(w, &there) }.is_ok() {
                lifted.push((w, was));
            }
        }
        for (w, _) in &lifted {
            send(*w, WM_NULL, 0, 0);
        }
        Lift(lifted)
    }
}

impl Drop for Lift {
    fn drop(&mut self) {
        for (w, was) in &mut self.0 {
            // What the op posted is taken first.
            send(*w, WM_NULL, 0, 0);
            was.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
            let _ = unsafe { SetWindowPlacement(*w, was) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{date, quoted};

    #[test]
    fn dates_and_times_are_read() {
        assert_eq!(date::parse("2027-01-04", false), Some([2027, 1, 4]));
        assert_eq!(date::parse("9:30", true), Some([9, 30, 0]));
        assert_eq!(date::parse("2027/01/04", false), None);
        assert_eq!(date::parse("2027-01", false), None);
    }

    #[test]
    fn arguments_survive_the_command_line() {
        assert_eq!(quoted("plain"), "plain");
        assert_eq!(quoted("a b"), "\"a b\"");
        assert_eq!(quoted(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quoted(r"C:\a dir\"), r#""C:\a dir\\""#);
        assert_eq!(quoted(""), "\"\"");
    }
}
