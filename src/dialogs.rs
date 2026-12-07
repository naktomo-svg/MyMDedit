//! Thin wrappers over OS-native dialogs and lists.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{COLORREF, ERROR_CANCELLED, HWND, LPARAM, S_OK, WPARAM};
use windows::Win32::Graphics::Gdi::{DEFAULT_CHARSET, EnumFontFamiliesExW, GetDC, LOGFONTW, ReleaseDC, TEXTMETRICW};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::{CC_RGBINIT, CHOOSECOLORW, ChooseColorW, CommDlgExtendedError};
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TASKDIALOGCONFIG_1,
    TD_INFORMATION_ICON, TDCBF_CANCEL_BUTTON, TDCBF_OK_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_ENABLE_HYPERLINKS,
    TDF_POSITION_RELATIVE_TO_WINDOW, TDN_HYPERLINK_CLICKED, TaskDialogIndirect,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOLDERID_Documents, FOS_FORCEFILESYSTEM, FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog,
    IFileSaveDialog, IShellItem, KF_FLAG_DEFAULT, SHCreateItemFromParsingName, SHGetKnownFolderItem, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HRESULT, HSTRING, PCWSTR, w};

use crate::log;
use crate::settings::{self, limits};

fn is_cancelled(e: &windows::core::Error) -> bool {
    e.code() == HRESULT::from_win32(ERROR_CANCELLED.0)
}

/// What both file dialogs share. Only file-system items: a phone over MTP, a library or
/// a zip folder has no path, and choosing one would otherwise end in an error after the
/// user has picked it. Then Documents as the folder to start in when the dialog has
/// nothing better. Both are conveniences the dialog works without, so failures are only
/// logged.
fn prepare(dlg: &IFileDialog) {
    let options = unsafe { dlg.GetOptions().and_then(|o| dlg.SetOptions(o | FOS_FORCEFILESYSTEM)) };
    if let Err(e) = options {
        log::error("SetOptions(FOS_FORCEFILESYSTEM)", &e);
    }
    let set = unsafe {
        SHGetKnownFolderItem::<IShellItem>(&FOLDERID_Documents, KF_FLAG_DEFAULT, None)
            .and_then(|docs| dlg.SetDefaultFolder(&docs))
    };
    if let Err(e) = set {
        log::error("SetDefaultFolder(Documents)", &e);
    }
}

fn item_path(item: &IShellItem) -> windows::core::Result<PathBuf> {
    unsafe {
        let p = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let s = p.to_string();
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(PathBuf::from(s?))
    }
}

/// The OS file-open dialog, filtered to Markdown/text. `folder` is applied with
/// `IFileDialog::SetFolder`, which — unlike `SetDefaultFolder` — is not overridden by
/// the folder the user last picked. `Ok(None)` means the user cancelled.
pub fn open_file(owner: HWND, folder: Option<&Path>) -> windows::core::Result<Option<PathBuf>> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let filters = [COMDLG_FILTERSPEC {
            pszName: w!("Markdown / テキスト (*.md;*.markdown;*.txt)"),
            pszSpec: w!("*.md;*.markdown;*.txt"),
        }];
        dlg.SetFileTypes(&filters)?;
        prepare(&dlg);
        // Only where the dialog starts: a folder gone since it was checked (or a dropped
        // network drive) is no reason to fail before the user has picked anything.
        if let Some(folder) = folder {
            let set = SHCreateItemFromParsingName(&HSTRING::from(folder.as_os_str()), None)
                .and_then(|item: IShellItem| dlg.SetFolder(&item));
            if let Err(e) = set {
                log::error(&format!("open_file SetFolder({})", folder.display()), &e);
            }
        }
        match dlg.Show(Some(owner)) {
            Err(e) if is_cancelled(&e) => return Ok(None),
            r => r?,
        }
        item_path(&dlg.GetResult()?).map(Some)
    }
}

/// The OS save dialog for a `.md` file. `Ok(None)` means the user cancelled.
pub fn save_file(owner: HWND, suggested_name: &str) -> windows::core::Result<Option<PathBuf>> {
    unsafe {
        let dlg: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        let filters = [COMDLG_FILTERSPEC { pszName: w!("Markdown"), pszSpec: w!("*.md") }];
        dlg.SetFileTypes(&filters)?;
        dlg.SetDefaultExtension(w!("md"))?;
        let stem = Path::new(suggested_name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        dlg.SetFileName(&HSTRING::from(stem))?;
        prepare(&dlg);
        match dlg.Show(Some(owner)) {
            Err(e) if is_cancelled(&e) => return Ok(None),
            r => r?,
        }
        item_path(&dlg.GetResult()?).map(Some)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiscardChoice {
    Save,
    Discard,
    Cancel,
}

/// What every task dialog of the app shares: its owner and title, placed over the owner,
/// and closed by Esc and the close box (which answer as キャンセル or the common button).
/// Each dialog fills in the rest with `..task_dialog_config(owner, title)`.
fn task_dialog_config(owner: HWND, title: PCWSTR) -> TASKDIALOGCONFIG {
    TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW,
        pszWindowTitle: title,
        ..Default::default()
    }
}

/// Shows `config` with `buttons` (the first being the default) and returns the id of the
/// one pressed. The buttons are borrowed for the whole call, which is all the time
/// TaskDialogIndirect reads them.
fn choose(config: TASKDIALOGCONFIG, buttons: &[TASKDIALOG_BUTTON]) -> windows::core::Result<i32> {
    let config = TASKDIALOGCONFIG {
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: buttons.first().map_or(0, |b| b.nButtonID),
        ..config
    };
    let mut pressed = 0;
    unsafe { TaskDialogIndirect(&config, Some(&mut pressed), None, None)? };
    Ok(pressed)
}

const BTN_SAVE: i32 = 100;
const BTN_DISCARD: i32 = 101;

/// 「保存する / 保存しない / キャンセル」.
pub fn confirm_discard(owner: HWND) -> windows::core::Result<DiscardChoice> {
    let buttons = [
        TASKDIALOG_BUTTON { nButtonID: BTN_SAVE, pszButtonText: w!("保存する") },
        TASKDIALOG_BUTTON { nButtonID: BTN_DISCARD, pszButtonText: w!("保存しない") },
    ];
    let config = TASKDIALOGCONFIG {
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszMainInstruction: w!("変更を保存しますか?"),
        pszContent: w!("編集内容が保存されていません。"),
        ..task_dialog_config(owner, w!("MyMDedit"))
    };
    Ok(match choose(config, &buttons)? {
        BTN_SAVE => DiscardChoice::Save,
        BTN_DISCARD => DiscardChoice::Discard,
        _ => DiscardChoice::Cancel,
    })
}

const BTN_YES: i32 = 102;
const BTN_NO: i32 = 103;

/// A two-way question: `yes`, or `no` (キャンセル when `None`). `Ok(true)` only for
/// `yes`; Esc and the close box count as `no`.
fn ask(owner: HWND, instruction: &str, content: &str, yes: &str, no: Option<&str>) -> windows::core::Result<bool> {
    let (instruction, content, yes) = (HSTRING::from(instruction), HSTRING::from(content), HSTRING::from(yes));
    let no = no.map(HSTRING::from);
    let mut buttons = vec![TASKDIALOG_BUTTON { nButtonID: BTN_YES, pszButtonText: PCWSTR(yes.as_ptr()) }];
    if let Some(no) = &no {
        buttons.push(TASKDIALOG_BUTTON { nButtonID: BTN_NO, pszButtonText: PCWSTR(no.as_ptr()) });
    }
    let config = TASKDIALOGCONFIG {
        dwCommonButtons: if no.is_some() { Default::default() } else { TDCBF_CANCEL_BUTTON },
        pszMainInstruction: PCWSTR(instruction.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        ..task_dialog_config(owner, w!("MyMDedit"))
    };
    Ok(choose(config, &buttons)? == BTN_YES)
}

/// The open file was changed by another program: 「読み込み直す / このまま」.
pub fn confirm_reload(owner: HWND, file_name: &str, dirty: bool) -> windows::core::Result<bool> {
    let content = if dirty {
        "読み込み直すと、まだ保存していない編集内容は失われます。"
    } else {
        "読み込み直すと、変更後の内容を表示します。"
    };
    ask(
        owner,
        &format!("{file_name} は別のアプリで変更されました。読み込み直しますか?"),
        content,
        "読み込み直す",
        Some("このまま"),
    )
}

/// Saving would overwrite changes another program made: 「上書きする / キャンセル」.
pub fn confirm_overwrite(owner: HWND, file_name: &str) -> windows::core::Result<bool> {
    ask(
        owner,
        &format!("{file_name} は開いたあとに別のアプリで変更されています。上書きしますか?"),
        "上書きすると、別のアプリで加えられた変更は失われます。",
        "上書きする",
        None,
    )
}

/// The project's page: `repository` in Cargo.toml.
const REPOSITORY_URL: &str = env!("CARGO_PKG_REPOSITORY");

/// `license` in Cargo.toml, as the exe's VERSIONINFO also shows it.
const LICENSE: &str = env!("CARGO_PKG_LICENSE");

/// The only pages the app ever opens in a browser. An enum rather than a URL string,
/// so nothing that came from a document can be handed to the shell through here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectPage {
    Repository,
    /// GitHub redirects it to the newest release.
    LatestRelease,
}

impl ProjectPage {
    pub fn url(self) -> String {
        match self {
            ProjectPage::Repository => REPOSITORY_URL.to_string(),
            ProjectPage::LatestRelease => format!("{REPOSITORY_URL}/releases/latest"),
        }
    }
}

/// Opens `page` in the default browser. The shell's own error UI is off: a failure is
/// returned (with the error ShellExecuteEx sets) for the caller to show on the banner.
pub fn open_project_page(owner: HWND, page: ProjectPage) -> windows::core::Result<()> {
    let url = HSTRING::from(page.url());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        hwnd: owner,
        lpVerb: w!("open"),
        lpFile: PCWSTR(url.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }
}

/// The body of バージョン情報. `webview2` is the installed runtime's version, if any.
pub fn about_text(version: &str, copyright: &str, webview2: Option<&str>) -> String {
    let host = REPOSITORY_URL.trim_start_matches("https://");
    format!(
        "バージョン {version}\nWindows 向けのシンプルな Markdown エディタ\n\n{copyright}\n{LICENSE} License\n\n\
         WebView2 ランタイム: {}\n\n<a href=\"{REPOSITORY_URL}\">{host}</a>",
        webview2.unwrap_or("見つかりません")
    )
}

/// 「バージョン情報」: the app's icon, `content` from [`about_text`], and its link opening
/// the project page. `Ok(Some(e))`: the dialog was shown, but its link could not be
/// opened — for the caller to report, like the menu's own 「GitHub のページを開く」.
pub fn show_about(owner: HWND, content: &str) -> windows::core::Result<Option<windows::core::Error>> {
    let link_error: Cell<Option<windows::core::Error>> = Cell::new(None);
    let content = HSTRING::from(content);
    let frame = task_dialog_config(owner, w!("バージョン情報"));
    let config = TASKDIALOGCONFIG {
        hInstance: unsafe { GetModuleHandleW(None)? }.into(),
        dwFlags: frame.dwFlags | TDF_ENABLE_HYPERLINKS,
        dwCommonButtons: TDCBF_OK_BUTTON,
        // MAKEINTRESOURCE(1): the app icon (res/app.rc), not an address.
        Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: PCWSTR(std::ptr::without_provenance(1)) },
        pszMainInstruction: w!("MyMDedit"),
        pszContent: PCWSTR(content.as_ptr()),
        Anonymous2: TASKDIALOGCONFIG_1 { pszFooterIcon: TD_INFORMATION_ICON },
        pszFooter: w!("同梱している第三者のソフトウェアのライセンスは THIRD-PARTY-NOTICES.txt にあります。"),
        pfCallback: Some(about_callback),
        // Outlives the dialog: TaskDialogIndirect returns only once it is closed.
        lpCallbackData: &raw const link_error as isize,
        ..frame
    };
    unsafe { TaskDialogIndirect(&config, None, None, None)? };
    Ok(link_error.into_inner())
}

unsafe extern "system" fn about_callback(
    hwnd: HWND,
    msg: TASKDIALOG_NOTIFICATIONS,
    _: WPARAM,
    lparam: LPARAM,
    data: isize,
) -> HRESULT {
    if msg == TDN_HYPERLINK_CLICKED {
        // The href as written in about_text; anything else is not followed.
        let href = unsafe { crate::win::lparam_string(lparam) };
        if href == ProjectPage::Repository.url()
            && let Err(e) = open_project_page(hwnd, ProjectPage::Repository)
        {
            log::error("about open_project_page", &e);
            // show_about's `link_error`, alive for the whole dialog.
            let link_error = unsafe { &*(data as *const Cell<Option<windows::core::Error>>) };
            link_error.set(Some(e));
        }
    }
    S_OK
}

/// 「ショートカット一覧」: `content` is the list, one line per shortcut.
pub fn show_shortcuts(owner: HWND, content: &str) -> windows::core::Result<()> {
    let content = HSTRING::from(content);
    let config = TASKDIALOGCONFIG {
        dwCommonButtons: TDCBF_OK_BUTTON,
        pszMainInstruction: w!("キーボードショートカット"),
        pszContent: PCWSTR(content.as_ptr()),
        ..task_dialog_config(owner, w!("ショートカット一覧"))
    };
    unsafe { TaskDialogIndirect(&config, None, None, None) }
}

pub fn parse_hex_color(hex: &str) -> Option<COLORREF> {
    // Checked first: `from_str_radix` also takes a leading `+` (`#+12345`).
    if !crate::settings::is_hex_color(hex) {
        return None;
    }
    let h = hex.strip_prefix('#')?;
    let full: String = match h.len() {
        3 => h.chars().flat_map(|c| [c, c]).collect(),
        6 => h.to_string(),
        _ => return None,
    };
    let v = u32::from_str_radix(&full, 16).ok()?;
    Some(crate::win::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

pub fn format_hex_color(c: COLORREF) -> String {
    format!("#{:02X}{:02X}{:02X}", c.0 & 0xFF, (c.0 >> 8) & 0xFF, (c.0 >> 16) & 0xFF)
}

/// What the color dialog shows in a custom-color slot nobody has filled.
const EMPTY_CUSTOM_COLOR: COLORREF = COLORREF(0x00FF_FFFF);

/// The color dialog's custom-color slots. ChooseColorW reads exactly 16 through a bare
/// pointer, and the settings keep as many: the one bound, checked against the other.
pub type CustomColors = [COLORREF; limits::CUSTOM_COLOR_COUNT];
const _: () = assert!(limits::CUSTOM_COLOR_COUNT == 16, "ChooseColorW's lpCustColors holds 16 colors");

/// The color dialog's custom-color slots from the saved list; the rest are empty.
pub fn custom_color_slots(saved: &[String]) -> CustomColors {
    let mut slots = [EMPTY_CUSTOM_COLOR; limits::CUSTOM_COLOR_COUNT];
    for (slot, hex) in slots.iter_mut().zip(saved) {
        if let Some(c) = parse_hex_color(hex) {
            *slot = c;
        }
    }
    slots
}

/// The slots as they are saved: trailing empty slots are dropped, since
/// `custom_color_slots` fills them back in — so settings.json lists only what was picked.
pub fn custom_colors_to_save(slots: &CustomColors) -> Vec<String> {
    let used = slots.iter().rposition(|&c| c != EMPTY_CUSTOM_COLOR).map_or(0, |i| i + 1);
    slots[..used].iter().map(|&c| format_hex_color(c)).collect()
}

/// The classic Windows 「色の設定」 dialog (basic colors + 16 custom colors).
/// `custom` is updated in place whatever the outcome — the native dialog keeps custom
/// color edits even when cancelled. Returns the chosen color, or `None` on cancel.
/// `Ok(None)` when the user cancelled; `Err` when the dialog could not be shown, which
/// the bare BOOL would otherwise pass off as a cancel.
pub fn choose_color(
    owner: HWND,
    initial: COLORREF,
    custom: &mut CustomColors,
) -> windows::core::Result<Option<COLORREF>> {
    let mut cc = CHOOSECOLORW {
        lStructSize: size_of::<CHOOSECOLORW>() as u32,
        hwndOwner: owner,
        rgbResult: initial,
        lpCustColors: custom.as_mut_ptr(),
        Flags: CC_RGBINIT,
        ..Default::default()
    };
    if unsafe { ChooseColorW(&mut cc) }.as_bool() {
        return Ok(Some(cc.rgbResult));
    }
    match unsafe { CommDlgExtendedError() }.0 {
        0 => Ok(None),
        code => Err(windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            format!("ChooseColorW: CommDlgExtendedError={code:#x}"),
        )),
    }
}

/// The family name an enumeration reported, or `None` for an empty name and for the
/// '@'-prefixed families, which are the vertical-writing variants of CJK fonts.
fn listed_face(lf: &LOGFONTW) -> Option<String> {
    let face = &lf.lfFaceName;
    let len = face.iter().position(|&c| c == 0).unwrap_or(face.len());
    let name = String::from_utf16_lossy(&face[..len]);
    (!name.is_empty() && !name.starts_with('@')).then_some(name)
}

unsafe extern "system" fn font_proc(lf: *const LOGFONTW, _tm: *const TEXTMETRICW, _type: u32, lparam: LPARAM) -> i32 {
    unsafe {
        let names = &mut *(lparam.0 as *mut Vec<String>);
        names.extend(listed_face(&*lf));
    }
    1
}

unsafe extern "system" fn first_face_proc(
    lf: *const LOGFONTW,
    _tm: *const TEXTMETRICW,
    _type: u32,
    lparam: LPARAM,
) -> i32 {
    unsafe {
        let found = &mut *(lparam.0 as *mut Option<String>);
        *found = listed_face(&*lf);
        // Stop at the first family reported.
        i32::from(found.is_none())
    }
}

/// The name GDI lists the installed family `name` under, or `None` when no family goes by
/// that name. A family has a name per language and the full enumeration
/// (`installed_fonts`) reports only one of them — the user's language's, so メイリオ and
/// not Meiryo on a Japanese system — while GDI matches a requested face name against all
/// of them: asking it for the one family is what tells "Meiryo" is installed.
fn family_face(name: &str) -> Option<String> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let mut lf = LOGFONTW { lfCharSet: DEFAULT_CHARSET, ..Default::default() };
    // A name that does not fit with its terminator, or that a NUL would cut short, would be
    // asked for as some other name.
    if units.is_empty() || units.len() >= lf.lfFaceName.len() || units.contains(&0) {
        return None;
    }
    lf.lfFaceName[..units.len()].copy_from_slice(&units);
    let mut found: Option<String> = None;
    unsafe {
        let hdc = GetDC(None);
        if hdc.is_invalid() {
            log::error("family_face", "GetDC failed");
            return None;
        }
        // Answers the callback's last return, not whether it worked: `found` tells.
        EnumFontFamiliesExW(hdc, &lf, Some(first_face_proc), LPARAM(&mut found as *mut _ as isize), 0);
        // Asked when the editor's font is applied, not on every paint: recorded every time,
        // as the GetDC failure above is.
        if ReleaseDC(None, hdc) == 0 {
            log::error("family_face", "the screen DC was not released");
        }
    }
    found
}

/// Every installed font family, sorted and deduplicated. Empty on failure.
pub fn installed_fonts() -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    unsafe {
        let hdc = GetDC(None);
        if hdc.is_invalid() {
            log::error("installed_fonts", "GetDC failed");
            return names;
        }
        let lf = LOGFONTW { lfCharSet: DEFAULT_CHARSET, ..Default::default() };
        // Answers the callback's last return, not whether it worked: an empty list tells.
        EnumFontFamiliesExW(hdc, &lf, Some(font_proc), LPARAM(&mut names as *mut _ as isize), 0);
        // Once at startup.
        if ReleaseDC(None, hdc) == 0 {
            log::error("installed_fonts", "the screen DC was not released");
        }
    }
    // There is always at least one font installed: empty means the enumeration failed,
    // which shows up as the icon font falling back and a two-entry font list.
    if names.is_empty() {
        log::error("installed_fonts", "EnumFontFamiliesExW found no fonts");
    }
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

/// The first family of a CSS-style list (`"Cascadia Mono, Consolas"`) that is installed,
/// for controls that take a single face name. A name's quotes come off by
/// `settings::unquoted_font_name` and the name inside is trimmed, as the settings check and
/// the preview's CSS (`render::format_css_font_family`) read it: the editor asks for the
/// same font the preview does.
///
/// A name `installed` does not hold is asked of GDI (`family_face`), which knows a family
/// by its name in every language: "Meiryo" resolves to the メイリオ the list holds on a
/// Japanese system, and the editor gets that listed name.
pub fn resolve_font<'a>(list: &'a str, installed: &[String], fallback: &'a str) -> String {
    resolve_font_by(list, installed, fallback, family_face)
}

/// `resolve_font` with GDI's lookup of a family by any of its names passed in as
/// `family_face`, so the choice can be tested without the fonts of the machine.
fn resolve_font_by<'a>(
    list: &'a str,
    installed: &[String],
    fallback: &'a str,
    family_face: impl Fn(&str) -> Option<String>,
) -> String {
    let candidates: Vec<&str> = list
        .split(',')
        .map(str::trim)
        .map(|s| settings::unquoted_font_name(s).map_or(s, str::trim))
        .filter(|s| !s.is_empty())
        .collect();
    candidates
        .iter()
        .find_map(|&c| {
            if installed.iter().any(|f| f.eq_ignore_ascii_case(c)) { Some(c.to_string()) } else { family_face(c) }
        })
        .or_else(|| candidates.first().filter(|_| installed.is_empty()).map(|s| s.to_string()))
        .unwrap_or_else(|| fallback.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_task_dialog_shares_one_frame() {
        let owner = HWND(0x1234 as *mut _);
        let c = task_dialog_config(owner, w!("MyMDedit"));
        // Copied out with `{ }`: the struct is packed, so its fields cannot be borrowed.
        assert_eq!({ c.cbSize }, size_of::<TASKDIALOGCONFIG>() as u32);
        assert_eq!({ c.hwndParent }, owner);
        assert_eq!({ c.dwFlags }, TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW, "Esc closes it");
        assert_eq!({ c.pszWindowTitle }, w!("MyMDedit"));
        assert!({ c.pButtons }.is_null() && { c.cButtons } == 0, "buttons only through choose");
    }

    #[test]
    fn about_lists_version_runtime_and_a_link_to_the_project() {
        let t = about_text("1.2.3", "Copyright (c) 2026 X", Some("141.0.1"));
        assert!(t.starts_with("バージョン 1.2.3\n"));
        assert!(t.contains("Copyright (c) 2026 X\nMIT License"));
        assert!(t.contains("WebView2 ランタイム: 141.0.1"));
        assert!(t.ends_with(&format!("<a href=\"{REPOSITORY_URL}\">github.com/naktomo-svg/MyMDedit</a>")));
        assert!(about_text("1", "c", None).contains("WebView2 ランタイム: 見つかりません"));
        assert_eq!(ProjectPage::Repository.url(), "https://github.com/naktomo-svg/MyMDedit");
        assert_eq!(ProjectPage::LatestRelease.url(), "https://github.com/naktomo-svg/MyMDedit/releases/latest");
    }

    #[test]
    fn hex_round_trip() {
        let c = parse_hex_color("#1E2F3A").unwrap();
        assert_eq!(format_hex_color(c), "#1E2F3A");
        assert_eq!(format_hex_color(parse_hex_color("#abc").unwrap()), "#AABBCC");
        assert!(parse_hex_color("red").is_none());
        assert!(parse_hex_color("#+12345").is_none());
        assert!(parse_hex_color("#+12").is_none());
    }

    #[test]
    fn custom_colors_save_only_the_used_slots() {
        // Never opened the palette, or emptied it: nothing to save.
        assert!(custom_colors_to_save(&custom_color_slots(&[])).is_empty());
        // A white in the middle is a real pick; only the empty tail goes.
        let saved: Vec<String> = ["#112233", "#FFFFFF", "#445566"].map(String::from).to_vec();
        let slots = custom_color_slots(&saved);
        assert_eq!(custom_colors_to_save(&slots), saved);
        // Saving and loading again gives the dialog the same 16 slots.
        assert_eq!(custom_color_slots(&custom_colors_to_save(&slots)), slots);
    }

    #[test]
    fn resolves_first_installed_font() {
        let installed = vec!["Consolas".to_string(), "Segoe UI".to_string()];
        assert_eq!(resolve_font_by("Cascadia Mono, Consolas", &installed, "x", no_gdi), "Consolas");
        assert_eq!(resolve_font_by("Nope", &installed, "Segoe UI", no_gdi), "Segoe UI");
    }

    /// GDI that knows no family beyond the list, so the tests do not depend on the fonts
    /// of the machine they run on.
    fn no_gdi(_: &str) -> Option<String> {
        None
    }

    /// The real lookup refuses a name it would have to ask for as some other name, before
    /// asking GDI anything.
    #[test]
    fn family_face_refuses_names_lf_face_name_cannot_hold() {
        assert_eq!(family_face(""), None);
        assert_eq!(family_face(&"x".repeat(32)), None);
        assert_eq!(family_face("Consolas\0"), None);
    }

    /// Quotes come off by `settings::unquoted_font_name`, the rule the settings check and
    /// the preview's CSS read names by: one matching pair around the whole name, the name
    /// inside trimmed. `' Meiryo '` is the font Meiryo to all three.
    #[test]
    fn a_quoted_name_is_read_as_the_settings_and_the_preview_read_it() {
        let installed = vec!["Meiryo".to_string(), "Yu Gothic UI".to_string()];
        assert_eq!(resolve_font_by("' Meiryo ', Consolas", &installed, "x", no_gdi), "Meiryo");
        assert_eq!(resolve_font_by("\"Yu Gothic UI\"", &installed, "x", no_gdi), "Yu Gothic UI");
        // Nothing installed is known (enumeration failed): the first name, unquoted.
        assert_eq!(resolve_font_by("' Meiryo ', Consolas", &[], "x", no_gdi), "Meiryo");
        // Quotes that are not one matching pair are part of the name, as the check reads
        // them (and refuses them), never half taken off.
        assert_eq!(resolve_font_by("'Meiryo\", Consolas", &[], "x", no_gdi), "'Meiryo\"");
    }

    /// What GDI does on a Japanese system: the list holds only メイリオ, and asking for
    /// the family by either name enumerates it under メイリオ.
    fn japanese_gdi(name: &str) -> Option<String> {
        (name.eq_ignore_ascii_case("Meiryo") || name == "メイリオ").then(|| "メイリオ".to_string())
    }

    #[test]
    fn a_family_listed_under_its_localized_name_is_found_by_its_english_name() {
        let installed = vec!["Consolas".to_string(), "メイリオ".to_string()];
        let resolve = |list| resolve_font_by(list, &installed, "x", japanese_gdi);
        // The editor gets the name GDI listed the family under.
        assert_eq!(resolve("Meiryo, Consolas"), "メイリオ");
        assert_eq!(resolve("'Meiryo'"), "メイリオ");
        // The list's order still decides: an earlier installed name wins, a later one
        // is reached past a missing one.
        assert_eq!(resolve("Consolas, Meiryo"), "Consolas");
        assert_eq!(resolve("Nope, Meiryo, Consolas"), "メイリオ");
        // The localized name works as it did.
        assert_eq!(resolve("メイリオ, Consolas"), "メイリオ");
        // A family GDI does not know by any name is still not installed.
        assert_eq!(resolve("Nope"), "x");
    }
}
