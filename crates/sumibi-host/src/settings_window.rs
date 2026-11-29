//! Standalone editor for next-start settings and explicit credential writes.
use std::{cell::Cell, path::PathBuf, rc::Rc, sync::Arc};
use sumibi_host::{
    credential_store::CredentialTask,
    provider::Provider,
    settings::{ProtectionProfile, Settings},
    settings_task::{SaveTaskError, SettingsSaveTask},
};
use windows::core::{w, Result as WinResult, PCWSTR};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{Input::KeyboardAndMouse::EnableWindow, WindowsAndMessaging::*},
};

const BS_AUTORADIOBUTTON: WINDOW_STYLE = WINDOW_STYLE(0x00000009);
const BS_AUTOCHECKBOX: WINDOW_STYLE = WINDOW_STYLE(0x00000003);
const BS_GROUPBOX: WINDOW_STYLE = WINDOW_STYLE(0x00000007);
const BST_CHECKED: usize = 1;
const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const EM_SETREADONLY: u32 = 0x00CF;
const ES_READONLY: isize = 0x0800;

#[derive(Default)]
struct Actions {
    save: Cell<bool>,
    provider: Cell<bool>,
    key_save: Cell<bool>,
    key_delete: Cell<bool>,
    continue_setup: Cell<bool>,
    debug_toggle: Cell<bool>,
    auto_conversion_toggle: Cell<bool>,
    budget_reset: Cell<bool>,
    close: Cell<bool>,
}
struct View {
    _icons: [Option<crate::app_icon::Icon>; 2],
    hwnd: HWND,
    provider: HWND,
    host: HWND,
    model: HWND,
    path: HWND,
    profile_standard: HWND,
    profile_strict: HWND,
    auto_conversion: HWND,
    auto_conversion_hint: HWND,
    budget_reset: HWND,
    decisions_threshold: HWND,
    budget_used: Cell<u64>,
    user_dictionary: HWND,
    save: HWND,
    secret: HWND,
    key_preview: HWND,
    key_save: HWND,
    key_delete: HWND,
    status: HWND,
    key_hint: HWND,
    continue_setup: Option<HWND>,
    debug_checkbox: Option<HWND>,
    actions: Rc<Actions>,
}
impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    key: WPARAM,
    data: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(|| unsafe {
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Actions;
        if !pointer.is_null() {
            if message == WM_NCDESTROY {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            if message == WM_CLOSE {
                (*pointer).close.set(true);
                return LRESULT(0);
            }
            if message == WM_COMMAND
                && key.0 & 0xffff == 30
                && key.0 >> 16 == CBN_SELCHANGE as usize
            {
                (*pointer).provider.set(true);
                return LRESULT(0);
            }
            if message == WM_COMMAND && key.0 & 0xffff == 1 && key.0 >> 16 == 0 {
                (*pointer).save.set(true);
                return LRESULT(0);
            }
            if message == WM_COMMAND && key.0 & 0xffff == 2 && key.0 >> 16 == 0 {
                (*pointer).close.set(true);
                return LRESULT(0);
            }
            if message == WM_COMMAND && key.0 & 0xffff == 3 && key.0 >> 16 == 0 {
                (*pointer).key_save.set(true);
                return LRESULT(0);
            }
            if message == WM_COMMAND && key.0 & 0xffff == 4 && key.0 >> 16 == 0 {
                (*pointer).key_delete.set(true);
                return LRESULT(0);
            }
            if message == WM_COMMAND && key.0 & 0xffff == 5 && key.0 >> 16 == 0 {
                (*pointer).continue_setup.set(true);
                return LRESULT(0);
            }
            if message == WM_COMMAND && key.0 & 0xffff == 6 && key.0 >> 16 == 0 {
                (*pointer).debug_toggle.set(true);
                return LRESULT(0);
            }
            if message == WM_COMMAND && key.0 & 0xffff == 24 && key.0 >> 16 == 0 {
                (*pointer).auto_conversion_toggle.set(true);
                return LRESULT(0);
            }
            if message == WM_COMMAND && key.0 & 0xffff == 26 && key.0 >> 16 == 0 {
                (*pointer).budget_reset.set(true);
                return LRESULT(0);
            }
        }
        DefWindowProcW(hwnd, message, key, data)
    })
    .unwrap_or(LRESULT(0))
}

fn secret_value(units: &[u16]) -> Result<String, ()> {
    if units.is_empty() || units.len() > 2560 || !units.iter().all(|unit| (33..=126).contains(unit))
    {
        return Err(());
    }
    String::from_utf16(units).map_err(|_| ())
}
fn read_secret(hwnd: HWND) -> Result<String, ()> {
    let mut buffer = [0u16; 2562];
    let count = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    let result = if count < 0 || count as usize >= buffer.len() - 1 {
        Err(())
    } else {
        secret_value(&buffer[..count as usize])
    };
    buffer.fill(0);
    result
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
fn set_text(hwnd: HWND, text: &str) {
    let text = wide(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(text.as_ptr()));
    }
}
fn text(hwnd: HWND) -> Result<String, &'static str> {
    let mut buffer = [0u16; 2050];
    let count = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    if count < 0 || count as usize >= buffer.len() - 1 {
        return Err("invalid field");
    }
    String::from_utf16(&buffer[..count as usize]).map_err(|_| "invalid field")
}
impl View {
    fn update_key_labels(&self) {
        let host = text(self.host).unwrap_or_default().to_ascii_lowercase();
        let (button, hint) = match host.as_str() {
            "generativelanguage.googleapis.com" => (
                "Gemini API キーをこのPCに保存",
                "保存した API キーは、Gemini での変換に使用します。",
            ),
            "api.openai.com" => (
                "OpenAI API キーをこのPCに保存",
                "保存した API キーは、OpenAI での変換に使用します。",
            ),
            _ => (
                "API キーをこのPCに保存",
                "保存した API キーは、この接続先での変換に使用します。",
            ),
        };
        for (control, label) in [(self.key_save, button), (self.key_hint, hint)] {
            if text(control).as_deref() != Ok(label) {
                set_text(control, label);
            }
        }
        let (auto_label, auto_hint) = if host == "generativelanguage.googleapis.com" {
            (
                "自動変換を有効にする（Gemini Decisions / gemini-decision-1）".to_owned(),
                format!(
                    "利用状況: {} / {} 回（英語・記号は自動スキップ）",
                    self.budget_used.get(),
                    sumibi_host::decisions::MAX_DECISIONS_BUDGET
                ),
            )
        } else {
            (
                "自動変換を有効にする（OpenAI Decisions / gpt-6-luna）".to_owned(),
                format!(
                    "利用状況: {} / {} 回（英語・記号は自動スキップ）",
                    self.budget_used.get(),
                    sumibi_host::decisions::MAX_DECISIONS_BUDGET
                ),
            )
        };
        for (control, label) in [
            (self.auto_conversion, auto_label.as_str()),
            (self.auto_conversion_hint, auto_hint.as_str()),
        ] {
            if text(control).as_deref() != Ok(label) {
                set_text(control, label);
            }
        }
    }
    fn update_editability(&self, idle: bool, key_destination_saved: bool, conflict: bool) {
        let selection = unsafe { SendMessageW(self.provider, CB_GETCURSEL, None, None).0 };
        let preset_selected = selection == 0 || selection == 1;
        let auto_checked = unsafe { SendMessageW(self.auto_conversion, BM_GETCHECK, None, None).0 }
            == BST_CHECKED as isize;
        unsafe {
            for field in [self.host, self.path] {
                let currently_readonly =
                    (GetWindowLongW(field, GWL_STYLE) & ES_READONLY as i32) != 0;
                if currently_readonly != preset_selected {
                    let _ = SendMessageW(
                        field,
                        EM_SETREADONLY,
                        Some(WPARAM(usize::from(preset_selected))),
                        None,
                    );
                }
            }
            for field in [
                self.provider,
                self.host,
                self.path,
                self.model,
                self.profile_standard,
                self.profile_strict,
                self.auto_conversion,
                self.user_dictionary,
            ] {
                let _ = EnableWindow(field, idle);
            }
            let _ = EnableWindow(self.decisions_threshold, idle && auto_checked);
            let _ = EnableWindow(self.budget_reset, idle && self.budget_used.get() > 0);
            if let Some(checkbox) = self.debug_checkbox {
                let _ = EnableWindow(checkbox, idle);
            }
            let key_enabled = idle && key_destination_saved && !conflict;
            let _ = EnableWindow(self.key_save, key_enabled);
            let _ = EnableWindow(self.key_delete, key_enabled);
            let _ = EnableWindow(self.secret, key_enabled);
        }
        if !key_destination_saved {
            let hint = "接続先が未保存です。先に上の「設定を保存」を押すと入力できます。";
            if text(self.key_hint).as_deref() != Ok(hint) {
                set_text(self.key_hint, hint);
            }
        }
    }
    fn update_key_preview(
        &self,
        masked_key: Option<&str>,
        key_destination_saved: bool,
        loading: bool,
    ) {
        let label = if !key_destination_saved {
            "現在設定中のキー: （接続先を保存すると確認できます）".to_owned()
        } else if loading {
            "現在設定中のキー: 確認中…".to_owned()
        } else if let Some(masked) = masked_key {
            format!("現在設定中のキー: {masked}")
        } else {
            "現在設定中のキー: 未設定".to_owned()
        };
        if text(self.key_preview).as_deref() != Ok(label.as_str()) {
            set_text(self.key_preview, &label);
        }
    }
    fn scheme_and_port(&self, baseline: &Settings) -> (sumibi_host::manual::Scheme, u16) {
        let selection = unsafe { SendMessageW(self.provider, CB_GETCURSEL, None, None).0 };
        if selection == 0 || selection == 1 {
            (sumibi_host::manual::Scheme::Https, 443)
        } else {
            (
                baseline.destination().scheme(),
                baseline.destination().port(),
            )
        }
    }
    fn matches_destination(&self, saved: &Settings) -> bool {
        let (scheme, port) = self.scheme_and_port(saved);
        let Ok(host) = text(self.host) else {
            return false;
        };
        let Ok(path) = text(self.path) else {
            return false;
        };
        sumibi_host::manual::Destination::for_chat_completions(scheme, &host, port, &path)
            .is_some_and(|destination| destination == *saved.destination())
    }
    fn new(settings: Option<&Settings>, visible: bool) -> WinResult<Self> {
        Self::with_setup(settings, visible, false)
    }

    fn with_setup(
        settings: Option<&Settings>,
        visible: bool,
        initial_setup: bool,
    ) -> WinResult<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = w!("SumibiHostSettings");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut _),
                lpszClassName: class,
                ..Default::default()
            };
            // One window per command; allow existing class registration across tests.
            if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(windows::core::Error::from_thread());
            }
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("Sumibi 設定"),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                624,
                if initial_setup { 776 } else { 820 },
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            let budget_used = sumibi_host::decisions::default_budget_path()
                .and_then(|budget_path| {
                    sumibi_host::decisions::BudgetManager::new(
                        budget_path,
                        sumibi_host::decisions::MAX_DECISIONS_BUDGET,
                    )
                    .ok()
                })
                .map_or(0, |manager| manager.consumed());
            let actions = Rc::new(Actions::default());
            let mut view = Self {
                _icons: crate::app_icon::set_window_icons(hwnd, instance.into()),
                hwnd,
                provider: HWND::default(),
                host: HWND::default(),
                model: HWND::default(),
                path: HWND::default(),
                profile_standard: HWND::default(),
                profile_strict: HWND::default(),
                auto_conversion: HWND::default(),
                auto_conversion_hint: HWND::default(),
                budget_reset: HWND::default(),
                decisions_threshold: HWND::default(),
                budget_used: Cell::new(budget_used),
                user_dictionary: HWND::default(),
                save: HWND::default(),
                secret: HWND::default(),
                key_preview: HWND::default(),
                key_save: HWND::default(),
                key_delete: HWND::default(),
                status: HWND::default(),
                key_hint: HWND::default(),
                continue_setup: None,
                debug_checkbox: None,
                actions,
            };
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::as_ptr(&view.actions) as isize);
            let child = |kind: PCWSTR,
                         label: &str,
                         style: WINDOW_STYLE,
                         x,
                         y,
                         width,
                         height,
                         id|
             -> WinResult<HWND> {
                let label = wide(label);
                let handle = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    kind,
                    PCWSTR(label.as_ptr()),
                    WS_CHILD | WS_VISIBLE | style,
                    x,
                    y,
                    width,
                    height,
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(instance.into()),
                    None,
                )?;
                SendMessageW(
                    handle,
                    WM_SETFONT,
                    Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)),
                    Some(LPARAM(1)),
                );
                Ok(handle)
            };
            child(
                w!("STATIC"),
                if initial_setup {
                    "プロバイダーを選び、基本設定を保存したあと API キーを保存してください。"
                } else {
                    "各枠のボタンまたは即時反映の案内に従って設定を変更できます。"
                },
                WINDOW_STYLE(0),
                18,
                12,
                576,
                20,
                0,
            )?;
            child(
                w!("BUTTON"),
                "基本設定（「設定を保存」でまとめて保存・反映）",
                BS_GROUPBOX,
                14,
                38,
                580,
                472,
                0,
            )?;
            child(
                w!("STATIC"),
                "プロバイダー",
                WINDOW_STYLE(0),
                28,
                62,
                90,
                24,
                0,
            )?;
            view.provider = child(
                w!("COMBOBOX"),
                "",
                WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(3),
                125,
                58,
                452,
                160,
                30,
            )?;
            for label in ["OpenAI", "Google Gemini", "その他（互換 API）"] {
                let label = wide(label);
                SendMessageW(
                    view.provider,
                    CB_ADDSTRING,
                    None,
                    Some(LPARAM(label.as_ptr() as isize)),
                );
            }
            let selected = match settings.map(|s| Provider::from_destination(s.destination())) {
                Some(Provider::OpenAi) => 0,
                Some(Provider::Google) => 1,
                _ => 2,
            };
            SendMessageW(view.provider, CB_SETCURSEL, Some(WPARAM(selected)), None);
            let mut fields = Vec::new();
            for (i, (label, value)) in [
                (
                    "ホスト名",
                    settings.map(|s| s.destination().host()).unwrap_or(""),
                ),
                ("モデル", settings.map(|s| s.model()).unwrap_or("")),
                (
                    "パス",
                    settings
                        .map(|s| s.destination().base_path())
                        .unwrap_or("/v1"),
                ),
            ]
            .iter()
            .enumerate()
            {
                let y = 94 + i as i32 * 34;
                child(w!("STATIC"), label, WINDOW_STYLE(0), 28, y + 4, 90, 24, 0)?;
                let edit = child(
                    w!("EDIT"),
                    value,
                    WS_BORDER | WS_TABSTOP | WINDOW_STYLE(0x80),
                    125,
                    y,
                    452,
                    26,
                    10 + i,
                )?;
                SendMessageW(edit, 0x00c5, Some(WPARAM(2048)), Some(LPARAM(0))); // EM_SETLIMITTEXT
                fields.push(edit);
            }
            view.host = fields[0];
            view.model = fields[1];
            view.path = fields[2];

            child(
                w!("STATIC"),
                "保護設定",
                WINDOW_STYLE(0),
                28,
                202,
                90,
                24,
                0,
            )?;
            view.profile_standard = child(
                w!("BUTTON"),
                "標準 (Standard: Notepad等一般アプリ対応)",
                BS_AUTORADIOBUTTON | WS_GROUP | WS_TABSTOP,
                125,
                200,
                275,
                24,
                21,
            )?;
            view.profile_strict = child(
                w!("BUTTON"),
                "厳格 (Strict: 高機密監査環境)",
                BS_AUTORADIOBUTTON,
                408,
                200,
                170,
                24,
                22,
            )?;

            let (std_check, strict_check) = match settings
                .map(Settings::protection_profile)
                .unwrap_or(ProtectionProfile::Standard)
            {
                ProtectionProfile::Standard => (BST_CHECKED, 0),
                ProtectionProfile::Strict => (0, BST_CHECKED),
            };
            SendMessageW(
                view.profile_standard,
                BM_SETCHECK,
                Some(WPARAM(std_check)),
                None,
            );
            SendMessageW(
                view.profile_strict,
                BM_SETCHECK,
                Some(WPARAM(strict_check)),
                None,
            );

            child(
                w!("STATIC"),
                "自動変換",
                WINDOW_STYLE(0),
                28,
                236,
                90,
                24,
                0,
            )?;
            view.auto_conversion = child(
                w!("BUTTON"),
                "自動変換を有効にする（OpenAI Decisions / gpt-6-luna）",
                WS_TABSTOP | BS_AUTOCHECKBOX,
                125,
                234,
                452,
                24,
                24,
            )?;
            SendMessageW(
                view.auto_conversion,
                BM_SETCHECK,
                Some(WPARAM(usize::from(
                    settings.is_some_and(Settings::auto_conversion),
                ))),
                None,
            );
            view.auto_conversion_hint =
                child(w!("STATIC"), "", WINDOW_STYLE(0), 125, 260, 340, 20, 0)?;
            view.budget_reset = child(
                w!("BUTTON"),
                "回数リセット",
                WS_TABSTOP,
                472,
                256,
                105,
                24,
                26,
            )?;

            child(
                w!("STATIC"),
                "判定閾値",
                WINDOW_STYLE(0),
                28,
                288,
                90,
                24,
                0,
            )?;
            let threshold_text = format!(
                "{}",
                settings.map_or(
                    sumibi_host::decisions::CONFIDENCE_THRESHOLD,
                    Settings::decisions_confidence_threshold,
                )
            );
            view.decisions_threshold = child(
                w!("EDIT"),
                &threshold_text,
                WS_BORDER | WS_TABSTOP | WINDOW_STYLE(0x80),
                125,
                284,
                90,
                26,
                25,
            )?;
            SendMessageW(
                view.decisions_threshold,
                0x00c5,
                Some(WPARAM(32)),
                Some(LPARAM(0)),
            );
            child(
                w!("STATIC"),
                "0.0〜1.0（既定: 0.5。高いほど慎重に自動変換）",
                WINDOW_STYLE(0),
                225,
                288,
                352,
                24,
                0,
            )?;

            child(
                w!("STATIC"),
                "ユーザー辞書（1行に よみ = 変換後。変換時に接続先へ送信します）",
                WINDOW_STYLE(0),
                28,
                320,
                548,
                20,
                0,
            )?;
            view.user_dictionary = child(
                w!("EDIT"),
                &settings
                    .map_or("", Settings::user_dictionary)
                    .replace('\n', "\r\n"),
                // ES_MULTILINE (0x0004) | ES_AUTOVSCROLL (0x0040) | ES_WANTRETURN (0x1000)
                WS_BORDER | WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(0x1044),
                28,
                342,
                548,
                76,
                23,
            )?;
            SendMessageW(view.user_dictionary, 0x00c5, Some(WPARAM(2048)), None);

            view.save = child(w!("BUTTON"), "設定を保存", WS_TABSTOP, 376, 428, 200, 30, 1)?;
            view.status = child(
                w!("STATIC"),
                "基本設定を変更した場合は「設定を保存」を押してください。",
                WINDOW_STYLE(0),
                28,
                464,
                548,
                36,
                0,
            )?;

            child(
                w!("BUTTON"),
                "API キー管理（この PC に安全に保存・即時反映）",
                BS_GROUPBOX,
                14,
                520,
                580,
                160,
                0,
            )?;
            view.key_preview = child(
                w!("STATIC"),
                "現在設定中のキー: 未設定",
                WINDOW_STYLE(0),
                28,
                546,
                548,
                22,
                0,
            )?;
            child(
                w!("STATIC"),
                "API キー",
                WINDOW_STYLE(0),
                28,
                576,
                90,
                24,
                0,
            )?;
            view.secret = child(
                w!("EDIT"),
                "",
                WS_BORDER | WS_TABSTOP | WINDOW_STYLE(0xa0),
                125,
                572,
                452,
                26,
                13,
            )?; // ES_PASSWORD | ES_AUTOHSCROLL
            SendMessageW(view.secret, 0x00c5, Some(WPARAM(2560)), Some(LPARAM(0)));
            view.key_delete = child(
                w!("BUTTON"),
                "API キーを削除",
                WS_TABSTOP,
                125,
                608,
                120,
                28,
                4,
            )?;
            view.key_save = child(
                w!("BUTTON"),
                "API キーをこのPCに保存",
                WS_TABSTOP,
                255,
                608,
                322,
                28,
                3,
            )?;
            view.key_hint = child(
                w!("STATIC"),
                "保存した API キーは、この接続先での変換に使用します。",
                WINDOW_STYLE(0),
                28,
                646,
                548,
                24,
                0,
            )?;

            view.update_key_labels();
            if initial_setup {
                let button = child(
                    w!("BUTTON"),
                    "送信の確認へ進む",
                    WS_TABSTOP,
                    376,
                    692,
                    218,
                    32,
                    5,
                )?;
                let _ = EnableWindow(button, false);
                view.continue_setup = Some(button);
            } else {
                child(
                    w!("BUTTON"),
                    "診断・ログ（チェック変更で即時保存・反映）",
                    BS_GROUPBOX,
                    14,
                    690,
                    580,
                    78,
                    0,
                )?;
                let checkbox = child(
                    w!("BUTTON"),
                    "デバッグモードを有効にする（Ctrl + J の変換対象と判定をこの PC に記録）",
                    WS_TABSTOP | BS_AUTOCHECKBOX,
                    28,
                    712,
                    548,
                    24,
                    6,
                )?;
                SendMessageW(
                    checkbox,
                    BM_SETCHECK,
                    Some(WPARAM(usize::from(sumibi_ipc::conversion_log::enabled()))),
                    None,
                );
                child(
                    w!("STATIC"),
                    "%LOCALAPPDATA%\\Sumibi\\conversion-logs に入力本文を平文で保存します。",
                    WINDOW_STYLE(0),
                    28,
                    738,
                    548,
                    20,
                    0,
                )?;
                view.debug_checkbox = Some(checkbox);
            }
            if settings.is_none() {
                set_text(
                    view.status,
                    "先に「設定を保存」を押すと、API キーを入力・保存できます。",
                );
            }
            view.update_editability(true, settings.is_some(), false);
            view.update_key_preview(None, settings.is_some(), false);
            if SetTimer(Some(hwnd), 1, 50, None) == 0 {
                return Err(windows::core::Error::from_thread());
            }
            if visible {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            Ok(view)
        }
    }
}

#[derive(Clone, Copy)]
enum KeyOperation {
    Save,
    Delete,
    Reload,
}

pub fn run(path: PathBuf) -> Result<(), &'static str> {
    edit(path, false).map(|_| ())
}

pub fn run_initial_setup(path: PathBuf) -> Result<bool, &'static str> {
    edit(path, true)
}

fn edit(path: PathBuf, initial_setup: bool) -> Result<bool, &'static str> {
    let mut baseline = load_for_editor(&path)?;
    if baseline.is_some() {
        Settings::upgrade_credentials(&path)
            .map_err(|_| "credential migration failed; settings not changed")?;
        baseline = load_for_editor(&path)?;
    }
    // In-memory placeholder only, never displayed or saved. The first save
    // replaces it with user-entered settings; key controls stay disabled until then.
    let draft = Settings::new(
        sumibi_host::manual::Scheme::Https,
        "setup.invalid",
        443,
        "/v1",
        "configure-model",
    )
    .map_err(|_| "settings unavailable")?;
    let authority = Arc::new(
        baseline
            .as_ref()
            .unwrap_or(&draft)
            .new_authority()
            .map_err(|_| "settings unavailable")?,
    );
    let view = if initial_setup {
        View::with_setup(baseline.as_ref(), true, true)
    } else {
        View::new(baseline.as_ref(), true)
    }
    .map_err(|_| "settings window unavailable")?;
    let mut key_saved = false;
    let mut pending: Option<(SettingsSaveTask, Settings)> = None;
    let mut key_pending: Option<(CredentialTask, KeyOperation)> = if baseline.is_some() {
        CredentialTask::reload(authority.clone())
            .ok()
            .map(|task| (task, KeyOperation::Reload))
    } else {
        None
    };
    let mut settings_conflict = false;
    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 < 0 {
            return Err("settings message loop failed");
        }
        if result.0 == 0 {
            break;
        }
        unsafe {
            if !IsDialogMessageW(view.hwnd, &message).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        if view.actions.debug_toggle.replace(false) {
            if let Some(checkbox) = view.debug_checkbox {
                let checked = unsafe { SendMessageW(checkbox, BM_GETCHECK, None, None).0 }
                    == BST_CHECKED as isize;
                if sumibi_ipc::conversion_log::set_enabled(checked).is_err() {
                    let enabled = sumibi_ipc::conversion_log::enabled();
                    unsafe {
                        SendMessageW(
                            checkbox,
                            BM_SETCHECK,
                            Some(WPARAM(usize::from(enabled))),
                            None,
                        )
                    };
                    set_text(view.status, "デバッグモードの設定を保存できませんでした。");
                }
            }
        }
        if view.actions.provider.replace(false) && pending.is_none() && key_pending.is_none() {
            let selection = unsafe { SendMessageW(view.provider, CB_GETCURSEL, None, None).0 };
            let provider = match selection {
                0 => Provider::OpenAi,
                1 => Provider::Google,
                _ => Provider::Other,
            };
            if let Some((host, path, model)) = provider.preset() {
                set_text(view.host, host);
                set_text(view.path, path);
                set_text(view.model, model);
            }
            set_text(view.secret, "");
            set_text(
                view.status,
                "先に「設定を保存」を押すと、API キーを入力・保存できます。",
            );
        }
        view.update_key_labels();
        let key_destination_saved = baseline
            .as_ref()
            .is_some_and(|saved| view.matches_destination(saved));
        if !key_destination_saved {
            set_text(view.secret, "");
        }
        if view.actions.budget_reset.replace(false) && pending.is_none() && key_pending.is_none() {
            match sumibi_host::decisions::reset_default_budget() {
                Ok(()) => {
                    view.budget_used.set(0);
                    view.update_key_labels();
                    set_text(view.status, "自動変換の利用回数をリセットしました。");
                }
                Err(_) => {
                    set_text(
                        view.status,
                        "自動変換の利用回数をリセットできませんでした。",
                    );
                }
            }
        }
        if view.actions.auto_conversion_toggle.replace(false) {
            let checked = unsafe { SendMessageW(view.auto_conversion, BM_GETCHECK, None, None).0 }
                == BST_CHECKED as isize;
            if checked {
                let is_gemini = text(view.host)
                    .unwrap_or_default()
                    .eq_ignore_ascii_case("generativelanguage.googleapis.com");
                let prompt = if is_gemini {
                    w!("自動変換（Gemini Decisions API）を有効にすると、入力中のテキストを Google（generativelanguage.googleapis.com / gemini-decision-1）へ自動送信して日本語かどうか判定します。\n\n利用には Gemini API キーが必要です（累積上限 10,000 回）。有効にしますか？")
                } else {
                    w!("自動変換（Decisions API）を有効にすると、入力中のテキストを OpenAI（api.openai.com / gpt-6-luna）へ自動送信して日本語かどうか判定します。\n\n利用には OpenAI API キーが必要です（累積上限 10,000 回）。有効にしますか？")
                };
                let confirmed = unsafe {
                    MessageBoxW(
                        Some(view.hwnd),
                        prompt,
                        w!("自動変換の送信確認"),
                        MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                    )
                } == IDYES;
                if !confirmed {
                    unsafe {
                        let _ =
                            SendMessageW(view.auto_conversion, BM_SETCHECK, Some(WPARAM(0)), None);
                    }
                }
            }
        }
        if view.actions.save.replace(false) && pending.is_none() && key_pending.is_none() {
            let profile = if unsafe { SendMessageW(view.profile_strict, BM_GETCHECK, None, None).0 }
                == BST_CHECKED as isize
            {
                ProtectionProfile::Strict
            } else {
                ProtectionProfile::Standard
            };
            let auto_conversion =
                unsafe { SendMessageW(view.auto_conversion, BM_GETCHECK, None, None).0 }
                    == BST_CHECKED as isize;
            let settings = text(view.host).and_then(|host| {
                text(view.model).and_then(|model| {
                    text(view.path).and_then(|base| {
                        Settings::new(
                            view.scheme_and_port(baseline.as_ref().unwrap_or(&draft)).0,
                            &host,
                            view.scheme_and_port(baseline.as_ref().unwrap_or(&draft)).1,
                            &base,
                            &model,
                        )
                        .map(|s| {
                            s.with_protection_profile(profile)
                                .with_auto_conversion(auto_conversion)
                        })
                        .map_err(|_| "invalid settings")
                        .and_then(|settings| {
                            let threshold = text(view.decisions_threshold)?
                                .trim()
                                .parse::<f64>()
                                .map_err(|_| "invalid threshold")?;
                            settings
                                .with_decisions_confidence_threshold(threshold)
                                .map_err(|_| "invalid threshold")
                        })
                        .and_then(|settings| {
                            settings
                                .with_user_dictionary(&text(view.user_dictionary)?)
                                .map_err(|_| "invalid dictionary")
                        })
                    })
                })
            });
            match settings {
                Ok(replacement) => match match baseline.clone() {
                    Some(expected) => SettingsSaveTask::start(
                        authority.clone(),
                        path.clone(),
                        expected,
                        replacement.clone(),
                    ),
                    None => SettingsSaveTask::create(
                        authority.clone(),
                        path.clone(),
                        replacement.clone(),
                    ),
                } {
                    Ok(task) => {
                        pending = Some((task, replacement));
                        unsafe {
                            let _ = EnableWindow(view.save, false);
                        }
                        set_text(view.status, "保存中…");
                    }
                    Err(_) => set_text(view.status, "保存処理を開始できませんでした。"),
                },
                Err("invalid threshold") => set_text(
                    view.status,
                    "判定閾値は 0.0〜1.0 の数値で入力してください。",
                ),
                Err("invalid dictionary") => set_text(
                    view.status,
                    "辞書は1行に「半角小文字のよみ = 変換後」を入力してください。\r\n読みの重複、100件または変換の文字数上限を確認してください。",
                ),
                Err(_) => set_text(view.status, "ホスト名・モデル・パスを確認してください。"),
            }
        }
        if view.actions.key_save.replace(false)
            && pending.is_none()
            && key_pending.is_none()
            && key_destination_saved
            && !settings_conflict
        {
            match read_secret(view.secret) {
                Ok(secret) => match CredentialTask::save(authority.clone(), secret) {
                    Ok(task) => {
                        key_pending = Some((task, KeyOperation::Save));
                        set_text(view.secret, "");
                        set_text(view.status, "キーを保存中…");
                    }
                    Err(_) => set_text(view.status, "キーの保存処理を開始できませんでした。"),
                },
                Err(()) => set_text(
                    view.status,
                    "キーは空白・改行なしの半角文字で入力してください。",
                ),
            }
        }
        if view.actions.key_delete.replace(false)
            && pending.is_none()
            && key_pending.is_none()
            && key_destination_saved
            && !settings_conflict
        {
            // Default to No. Only this explicit confirmation can start deletion.
            let confirmed = unsafe {
                MessageBoxW(Some(view.hwnd), w!("保存済みの接続先の Sumibi API キーを削除します。\n接続先とモデルの設定は残ります。削除しますか？"), w!("API キーの削除"), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2)
            } == IDYES;
            if confirmed {
                match CredentialTask::delete(authority.clone()) {
                    Ok(task) => {
                        key_pending = Some((task, KeyOperation::Delete));
                        set_text(view.secret, "");
                        set_text(view.status, "キーを削除中…");
                    }
                    Err(_) => set_text(view.status, "キーの削除処理を開始できませんでした。"),
                }
            }
        }
        if let Some((task, _)) = pending.as_mut() {
            if let Some(result) = task.try_take() {
                let (_, replacement) = pending.take().unwrap();
                let conflict = matches!(
                    result,
                    Err(SaveTaskError::Save(
                        sumibi_host::settings::SettingsError::Conflict
                            | sumibi_host::settings::SettingsError::AlreadyExists
                    ))
                );
                settings_conflict |= conflict;
                match result {
                    Ok(saved) => {
                        // This editor owns a fresh, never-advertised authority
                        // with no Broker or subscribers. The file is for the next launch.
                        let _version = saved.version();
                        baseline = Some(replacement);
                        key_saved = false;
                        set_text(view.status, "保存しました。次回起動時に適用されます。");
                        if key_pending.is_none() {
                            if let Ok(task) = CredentialTask::reload(authority.clone()) {
                                key_pending = Some((task, KeyOperation::Reload));
                            }
                        }
                    }
                    Err(_) if conflict => set_text(
                        view.status,
                        "別の保存を検出しました。画面を開き直してください。",
                    ),
                    Err(SaveTaskError::WorkerFailed) => set_text(
                        view.status,
                        "保存結果を確認できません。画面を開き直してください。",
                    ),
                    Err(_) => set_text(
                        view.status,
                        "保存できませんでした。設定は変更していません。",
                    ),
                }
            }
        }
        if let Some((task, operation)) = key_pending.as_mut() {
            if let Some(result) = task.try_take() {
                let operation = *operation;
                key_pending = None;
                match (operation, result) {
                    (KeyOperation::Save, Ok(update)) if update.outcome().is_ok() => {
                        key_saved = true;
                        set_text(
                            view.status,
                            if initial_setup {
                                "キーを保存しました。「送信の確認へ進む」を押してください。"
                            } else {
                                "キーを保存しました。送信への同意は別途必要です。"
                            },
                        );
                    }
                    (KeyOperation::Delete, Ok(update)) if update.outcome().is_ok() => {
                        key_saved = false;
                        set_text(view.status, "キーを削除しました。設定は残っています。")
                    }
                    (KeyOperation::Reload, Ok(update)) if update.outcome().is_ok() => {
                        use sumibi_host::manual::PolicySource;
                        key_saved = authority
                            .snapshot()
                            .is_some_and(|snapshot| snapshot.credential.is_some());
                    }
                    (KeyOperation::Reload, _) => {
                        key_saved = false;
                    }
                    (KeyOperation::Save, Ok(_)) => set_text(
                        view.status,
                        "キーを保存できませんでした。もう一度入力してください。",
                    ),
                    (KeyOperation::Delete, Ok(_)) => set_text(
                        view.status,
                        "キーを削除できませんでした。もう一度お試しください。",
                    ),
                    (_, Err(_)) => set_text(view.status, "キー操作の結果を確認できませんでした。"),
                }
            }
        }
        let idle = pending.is_none() && key_pending.is_none();
        let masked_preview = {
            use sumibi_host::manual::PolicySource;
            authority
                .snapshot()
                .and_then(|snapshot| snapshot.credential.map(|c| c.masked_preview()))
        };
        view.update_key_preview(
            masked_preview.as_deref(),
            key_destination_saved,
            key_pending.is_some(),
        );
        let can_continue = initial_setup
            && idle
            && key_saved
            && key_destination_saved
            && !settings_conflict
            && !view.actions.close.get();
        if view.actions.continue_setup.replace(false) && can_continue {
            return Ok(true);
        }
        view.update_editability(idle, key_destination_saved, settings_conflict);
        unsafe {
            if let Some(button) = view.continue_setup {
                let _ = EnableWindow(button, can_continue);
            }
            let _ = EnableWindow(
                view.save,
                idle && !settings_conflict && !view.actions.close.get(),
            );
        }
        if view.actions.close.get() && pending.is_none() && key_pending.is_none() {
            break;
        }
        if view.actions.close.get() {
            set_text(view.status, "保存の完了を待ってから閉じます…");
        }
    }
    Ok(false)
}

fn load_for_editor(path: &std::path::Path) -> Result<Option<Settings>, &'static str> {
    if !path.is_absolute() {
        return Err("settings path must be absolute");
    }
    match path.try_exists() {
        Ok(false) => Ok(None),
        Ok(true) => Settings::load(path)
            .map(Some)
            .map_err(|_| "settings unavailable; existing file was not changed"),
        Err(_) => Err("settings unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gemini_view_restores_provider_and_disables_key_binding_for_unsaved_host() {
        let settings = Settings::new(
            sumibi_host::manual::Scheme::Https,
            "generativelanguage.googleapis.com",
            443,
            "/v1beta/openai",
            "custom-gemini",
        )
        .unwrap();
        let view = View::new(Some(&settings), false).unwrap();
        assert_eq!(
            unsafe { SendMessageW(view.provider, CB_GETCURSEL, None, None).0 },
            1
        );
        assert_eq!(text(view.model).unwrap(), "custom-gemini");
        assert!(view.matches_destination(&settings));
        set_text(view.path, "/v1beta/openai/");
        assert!(view.matches_destination(&settings));
        set_text(view.host, "other.test");
        assert!(!view.matches_destination(&settings));
    }
    #[test]
    fn first_run_view_has_empty_destination_and_disabled_key_controls() {
        use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
        let view = View::with_setup(None, false, true).expect("create first-run view");
        assert_eq!(text(view.host).unwrap(), "");
        assert_eq!(text(view.model).unwrap(), "");
        assert_eq!(text(view.path).unwrap(), "/v1");
        unsafe {
            assert!(!IsWindowEnabled(view.key_save).as_bool());
            assert!(!IsWindowEnabled(view.key_delete).as_bool());
            assert!(!IsWindowEnabled(view.secret).as_bool());
            assert!(!IsWindowEnabled(view.continue_setup.unwrap()).as_bool());
        }
    }

    #[test]
    fn missing_settings_open_first_run_but_corrupt_settings_are_preserved() {
        let dir = std::env::temp_dir().join(format!("sumibi-first-run-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("settings.json");
        assert!(load_for_editor(&path).unwrap().is_none());
        assert!(!path.exists());
        std::fs::write(&path, b"broken fixture").unwrap();
        assert!(load_for_editor(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"broken fixture");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn secret_input_rejects_invalid_text_without_accessing_the_store() {
        assert!(secret_value(&[]).is_err());
        for value in ["has space", "line\nbreak", "日本語", "\0"] {
            assert!(secret_value(&value.encode_utf16().collect::<Vec<_>>()).is_err());
        }
        assert!(secret_value(&vec![b'a' as u16; 2561]).is_err());
        assert!(secret_value(&vec![b'a' as u16; 2560]).is_ok());
        assert!(secret_value(&"synthetic-key".encode_utf16().collect::<Vec<_>>()).is_ok());
    }

    #[test]
    fn view_initializes_and_reads_protection_profile_radio_buttons() {
        use sumibi_host::manual::Scheme;

        // 1. Standard profile initialization
        let standard_settings =
            Settings::new(Scheme::Https, "api.example.test", 443, "/v1", "gpt-4o").unwrap();
        assert_eq!(
            standard_settings.protection_profile(),
            ProtectionProfile::Standard
        );

        let view_standard =
            View::new(Some(&standard_settings), false).expect("create standard view");
        unsafe {
            assert_eq!(
                SendMessageW(view_standard.profile_standard, BM_GETCHECK, None, None).0,
                BST_CHECKED as isize
            );
            assert_eq!(
                SendMessageW(view_standard.profile_strict, BM_GETCHECK, None, None).0,
                0
            );
        }
        drop(view_standard);

        // 2. Strict profile initialization
        let strict_settings = standard_settings
            .clone()
            .with_protection_profile(ProtectionProfile::Strict);
        assert_eq!(
            strict_settings.protection_profile(),
            ProtectionProfile::Strict
        );

        let view_strict = View::new(Some(&strict_settings), false).expect("create strict view");
        unsafe {
            assert_eq!(
                SendMessageW(view_strict.profile_strict, BM_GETCHECK, None, None).0,
                BST_CHECKED as isize
            );
            assert_eq!(
                SendMessageW(view_strict.profile_standard, BM_GETCHECK, None, None).0,
                0
            );

            // 3. Simulate switching from Strict to Standard via radio button check
            let _ = SendMessageW(
                view_strict.profile_standard,
                BM_SETCHECK,
                Some(WPARAM(BST_CHECKED)),
                None,
            );
            let _ = SendMessageW(
                view_strict.profile_strict,
                BM_SETCHECK,
                Some(WPARAM(0)),
                None,
            );

            assert_eq!(
                SendMessageW(view_strict.profile_standard, BM_GETCHECK, None, None).0,
                BST_CHECKED as isize
            );
            assert_eq!(
                SendMessageW(view_strict.profile_strict, BM_GETCHECK, None, None).0,
                0
            );
        }
        drop(view_strict);
    }

    #[test]
    fn view_initializes_and_reads_auto_conversion_checkbox() {
        use sumibi_host::manual::Scheme;

        let default_settings =
            Settings::new(Scheme::Https, "api.openai.com", 443, "/v1", "gpt-4o").unwrap();
        assert!(!default_settings.auto_conversion());
        let view_off = View::new(Some(&default_settings), false).expect("create off view");
        unsafe {
            assert_eq!(
                SendMessageW(view_off.auto_conversion, BM_GETCHECK, None, None).0,
                0
            );
        }
        drop(view_off);

        let enabled_settings = default_settings.with_auto_conversion(true);
        assert!(enabled_settings.auto_conversion());
        let view_on = View::new(Some(&enabled_settings), false).expect("create on view");
        unsafe {
            assert_eq!(
                SendMessageW(view_on.auto_conversion, BM_GETCHECK, None, None).0,
                BST_CHECKED as isize
            );
        }
        assert!(text(view_on.auto_conversion)
            .unwrap()
            .contains("OpenAI Decisions"));
        drop(view_on);

        let gemini_settings = Settings::new(
            Scheme::Https,
            "generativelanguage.googleapis.com",
            443,
            "/v1beta/openai",
            "gemini-3.6-flash",
        )
        .unwrap()
        .with_auto_conversion(true);
        let view_gemini = View::new(Some(&gemini_settings), false).expect("create gemini view");
        assert!(text(view_gemini.auto_conversion)
            .unwrap()
            .contains("Gemini Decisions"));
        drop(view_gemini);
    }

    #[test]
    fn view_initializes_decisions_threshold_field() {
        let default_settings = Settings::new(
            sumibi_host::manual::Scheme::Https,
            "example.test",
            443,
            "/v1",
            "gpt-6-luna",
        )
        .unwrap();
        let view_default = View::new(Some(&default_settings), false).expect("create default view");
        assert_eq!(text(view_default.decisions_threshold).unwrap(), "0.5");
        drop(view_default);

        let custom_settings = default_settings
            .with_decisions_confidence_threshold(0.8)
            .unwrap();
        let view_custom = View::new(Some(&custom_settings), false).expect("create custom view");
        assert_eq!(text(view_custom.decisions_threshold).unwrap(), "0.8");
        drop(view_custom);
    }

    #[test]
    fn view_reflects_editability_for_presets_and_auto_conversion() {
        use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;

        let preset_settings = Settings::new(
            sumibi_host::manual::Scheme::Https,
            "generativelanguage.googleapis.com",
            443,
            "/v1beta/openai/chat/completions",
            "gemini-3.6-flash",
        )
        .unwrap();
        let view_preset = View::new(Some(&preset_settings), false).expect("create preset view");
        unsafe {
            assert_ne!(
                GetWindowLongW(view_preset.host, GWL_STYLE) & ES_READONLY as i32,
                0
            );
            assert_ne!(
                GetWindowLongW(view_preset.path, GWL_STYLE) & ES_READONLY as i32,
                0
            );
            assert_eq!(
                GetWindowLongW(view_preset.model, GWL_STYLE) & ES_READONLY as i32,
                0
            );
            assert!(!IsWindowEnabled(view_preset.decisions_threshold).as_bool());
        }
        drop(view_preset);

        let custom_auto = Settings::new(
            sumibi_host::manual::Scheme::Https,
            "custom.example.test",
            443,
            "/v1",
            "gpt-6-luna",
        )
        .unwrap()
        .with_auto_conversion(true);
        let view_custom = View::new(Some(&custom_auto), false).expect("create custom auto view");
        unsafe {
            assert_eq!(
                GetWindowLongW(view_custom.host, GWL_STYLE) & ES_READONLY as i32,
                0
            );
            assert_eq!(
                GetWindowLongW(view_custom.path, GWL_STYLE) & ES_READONLY as i32,
                0
            );
            assert!(IsWindowEnabled(view_custom.decisions_threshold).as_bool());
        }
        drop(view_custom);
    }

    #[test]
    fn view_updates_masked_api_key_preview_states() {
        let settings = Settings::new(
            sumibi_host::manual::Scheme::Https,
            "generativelanguage.googleapis.com",
            443,
            "/v1beta/openai/chat/completions",
            "gemini-3.6-flash",
        )
        .unwrap();
        let view = View::new(Some(&settings), false).expect("create view");
        assert_eq!(text(view.key_preview).unwrap(), "現在設定中のキー: 未設定");

        view.update_key_preview(None, true, true);
        assert_eq!(text(view.key_preview).unwrap(), "現在設定中のキー: 確認中…");

        view.update_key_preview(Some("*****abcd"), true, false);
        assert_eq!(
            text(view.key_preview).unwrap(),
            "現在設定中のキー: *****abcd"
        );

        view.update_key_preview(Some("*****abcd"), false, false);
        assert_eq!(
            text(view.key_preview).unwrap(),
            "現在設定中のキー: （接続先を保存すると確認できます）"
        );
    }

    #[test]
    fn view_user_dictionary_accepts_multiline_return() {
        let settings = Settings::new(
            sumibi_host::manual::Scheme::Https,
            "generativelanguage.googleapis.com",
            443,
            "/v1beta/openai/chat/completions",
            "gemini-3.6-flash",
        )
        .unwrap();
        let view = View::new(Some(&settings), false).expect("create view");
        let style = unsafe { GetWindowLongW(view.user_dictionary, GWL_STYLE) };
        // ES_MULTILINE (0x0004) | ES_AUTOVSCROLL (0x0040) | ES_WANTRETURN (0x1000)
        assert_eq!(style & 0x1044, 0x1044);
    }

    #[test]
    fn view_has_budget_reset_button_and_updates_label() {
        let settings = Settings::new(
            sumibi_host::manual::Scheme::Https,
            "generativelanguage.googleapis.com",
            443,
            "/v1beta/openai/chat/completions",
            "gemini-3.6-flash",
        )
        .unwrap();
        let view = View::new(Some(&settings), false).expect("create view");
        assert_eq!(text(view.budget_reset).unwrap(), "回数リセット");

        view.budget_used.set(42);
        view.update_key_labels();
        assert!(text(view.auto_conversion_hint)
            .unwrap()
            .contains("利用状況: 42 /"));

        view.budget_used.set(0);
        view.update_key_labels();
        assert!(text(view.auto_conversion_hint)
            .unwrap()
            .contains("利用状況: 0 /"));
    }
}
