//! Zero-dependency English (`en`) and Korean (`ko`) localization for Computer Mirror.
//!
//! Resolution priority:
//! 1. Environment variable `CM_LANG` or `COMPUTER_MIRROR_LANG` (`en`, `ko`, `auto`)
//! 2. `computer-mirror.toml` (`[viewer] language = "auto" | "en" | "ko"`)
//! 3. OS UI language (`GetUserDefaultUILanguage()` on Windows, `LC_ALL`/`LC_MESSAGES`/`LANG`
//!    and macOS `AppleLanguages` on Unix): Korean OS -> `Lang::Ko`, all other locales -> `Lang::En`.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Lang {
    #[default]
    En = 0,
    Ko = 1,
}

const UNINITIALIZED: u8 = 255;
static ACTIVE_LANG: AtomicU8 = AtomicU8::new(UNINITIALIZED);

#[cfg(test)]
std::thread_local! {
    static TEST_LANG_OVERRIDE: std::cell::Cell<u8> = const { std::cell::Cell::new(UNINITIALIZED) };
}

impl Lang {
    /// Parses an explicit language token into `Some(Lang)`.
    /// `"auto"` and empty strings return `None` (defer to OS auto-detection).
    pub fn parse(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "auto" || lower == "system" || lower == "default" {
            return None;
        }
        if lower == "ko"
            || lower.starts_with("ko-")
            || lower.starts_with("ko_")
            || lower == "kr"
            || lower == "kor"
            || lower == "korean"
            || raw.trim() == "한국어"
        {
            return Some(Self::Ko);
        }
        if lower == "en"
            || lower.starts_with("en-")
            || lower.starts_with("en_")
            || lower == "eng"
            || lower == "english"
        {
            return Some(Self::En);
        }
        None
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Ko => "ko",
        }
    }

    pub const fn html_lang(self) -> &'static str {
        self.code()
    }

    pub const fn speech_locale(self) -> &'static str {
        match self {
            Self::En => "en-US",
            Self::Ko => "ko-KR",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::Ko => "한국어",
        }
    }

    pub const fn is_korean(self) -> bool {
        matches!(self, Self::Ko)
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Ko,
            _ => Self::En,
        }
    }
}

/// Normalizes a persisted language setting into `"auto"`, `"en"`, or `"ko"`.
pub fn normalize_setting(raw: &str) -> &'static str {
    match Lang::parse(raw) {
        Some(Lang::En) => "en",
        Some(Lang::Ko) => "ko",
        None => "auto",
    }
}

/// Converts a Windows `LANGID` into `Lang` (`PRIMARYLANGID == 0x12` = Korean, else English).
pub const fn langid_to_lang(lang_id: u16) -> Lang {
    if (lang_id & 0x03FF) == 0x12 {
        Lang::Ko
    } else {
        Lang::En
    }
}

/// Parses a POSIX locale string such as `ko_KR.UTF-8`, `en_US.UTF-8`, `ko:en`, or `C`.
/// Returns `None` for empty / `"C"` / `"POSIX"` placeholders.
pub fn parse_posix_locale(raw: &str) -> Option<Lang> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    for entry in trimmed.split(':') {
        let token = entry
            .split('.')
            .next()
            .unwrap_or("")
            .split('@')
            .next()
            .unwrap_or("")
            .trim();
        if token.is_empty()
            || token.eq_ignore_ascii_case("C")
            || token.eq_ignore_ascii_case("POSIX")
        {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower == "ko" || lower.starts_with("ko_") || lower.starts_with("ko-") {
            return Some(Lang::Ko);
        }
        return Some(Lang::En);
    }
    None
}

#[cfg(windows)]
extern "system" {
    fn GetUserDefaultUILanguage() -> u16;
}

#[cfg(target_os = "macos")]
fn detect_macos_apple_languages() -> Option<Lang> {
    let out = std::process::Command::new("defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let cleaned = line
            .trim()
            .trim_matches(|c| c == '(' || c == ')' || c == ',' || c == '"' || c == ' ');
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        if lower == "ko" || lower.starts_with("ko-") || lower.starts_with("ko_") {
            return Some(Lang::Ko);
        }
        return Some(Lang::En);
    }
    None
}

/// Detects the current OS UI language.
/// Korean OS resolves to `Lang::Ko`; all other locales default to `Lang::En`.
pub fn detect_os_lang() -> Lang {
    #[cfg(windows)]
    {
        let lang_id = unsafe { GetUserDefaultUILanguage() };
        if lang_id != 0 {
            return langid_to_lang(lang_id);
        }
    }

    for key in ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"] {
        if let Ok(val) = std::env::var(key) {
            if let Some(lang) = parse_posix_locale(&val) {
                return lang;
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(lang) = detect_macos_apple_languages() {
            return lang;
        }
    }

    Lang::En
}

fn env_override() -> Option<String> {
    for key in ["CM_LANG", "COMPUTER_MIRROR_LANG"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Resolves a configured language setting (`"auto"`, `"en"`, `"ko"`) against OS auto-detection.
pub fn resolve_setting(setting: &str) -> Lang {
    Lang::parse(setting).unwrap_or_else(detect_os_lang)
}

/// Initializes the active language from `CM_LANG` / `COMPUTER_MIRROR_LANG` env override,
/// falling back to `config_language`, and finally to OS auto-detection.
pub fn init_from_config(config_language: &str) -> Lang {
    let effective = if let Some(env_val) = env_override() {
        if env_val.eq_ignore_ascii_case("auto") {
            detect_os_lang()
        } else {
            Lang::parse(&env_val).unwrap_or_else(|| resolve_setting(config_language))
        }
    } else {
        resolve_setting(config_language)
    };
    ACTIVE_LANG.store(effective as u8, Ordering::Relaxed);
    effective
}

/// Explicitly sets the active runtime language.
pub fn set_lang(lang: Lang) {
    ACTIVE_LANG.store(lang as u8, Ordering::Relaxed);
}

/// Updates the active runtime language from a UI/config setting (`"auto"`, `"en"`, `"ko"`).
pub fn set_lang_setting(setting: &str) -> Lang {
    let lang = resolve_setting(setting);
    set_lang(lang);
    lang
}

/// Returns the active runtime language, initializing lazily if not yet configured.
pub fn current_lang() -> Lang {
    #[cfg(test)]
    {
        let ov = TEST_LANG_OVERRIDE.with(|c| c.get());
        if ov != UNINITIALIZED {
            return Lang::from_u8(ov);
        }
    }
    let raw = ACTIVE_LANG.load(Ordering::Relaxed);
    if raw == UNINITIALIZED {
        let detected = init_from_config("auto");
        return detected;
    }
    Lang::from_u8(raw)
}

pub fn is_korean() -> bool {
    current_lang().is_korean()
}

/// Selects the localized string for the active runtime language.
#[inline]
pub fn tr(en: &'static str, ko: &'static str) -> &'static str {
    tr_for(current_lang(), en, ko)
}

/// Selects the localized string for an explicit `Lang`.
#[inline]
pub const fn tr_for(lang: Lang, en: &'static str, ko: &'static str) -> &'static str {
    match lang {
        Lang::En => en,
        Lang::Ko => ko,
    }
}

/// Runs `f` with a thread-local language override in unit tests so parallel tests never race.
#[cfg(test)]
pub fn with_test_lang<T>(lang: Lang, f: impl FnOnce() -> T) -> T {
    let prev = TEST_LANG_OVERRIDE.with(|c| {
        let old = c.get();
        c.set(lang as u8);
        old
    });
    struct Reset(u8);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LANG_OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let _guard = Reset(prev);
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_explicit_and_auto_language_tokens() {
        assert_eq!(Lang::parse("en"), Some(Lang::En));
        assert_eq!(Lang::parse("en-US"), Some(Lang::En));
        assert_eq!(Lang::parse("English"), Some(Lang::En));
        assert_eq!(Lang::parse("ko"), Some(Lang::Ko));
        assert_eq!(Lang::parse("ko-KR"), Some(Lang::Ko));
        assert_eq!(Lang::parse("ko_KR"), Some(Lang::Ko));
        assert_eq!(Lang::parse("한국어"), Some(Lang::Ko));
        assert_eq!(Lang::parse("auto"), None);
        assert_eq!(Lang::parse(""), None);
        assert_eq!(Lang::parse("fr-FR"), None);

        assert_eq!(normalize_setting("en-US"), "en");
        assert_eq!(normalize_setting("ko-KR"), "ko");
        assert_eq!(normalize_setting("auto"), "auto");
        assert_eq!(normalize_setting("ja"), "auto");
    }

    #[test]
    fn maps_windows_langid_and_posix_locales_with_english_default() {
        assert_eq!(langid_to_lang(0x0412), Lang::Ko); // ko-KR
        assert_eq!(langid_to_lang(0x0409), Lang::En); // en-US
        assert_eq!(langid_to_lang(0x0411), Lang::En); // ja-JP -> English fallback
        assert_eq!(langid_to_lang(0x0804), Lang::En); // zh-CN -> English fallback

        assert_eq!(parse_posix_locale("ko_KR.UTF-8"), Some(Lang::Ko));
        assert_eq!(parse_posix_locale("ko_KR.utf8@euro"), Some(Lang::Ko));
        assert_eq!(parse_posix_locale("en_US.UTF-8"), Some(Lang::En));
        assert_eq!(parse_posix_locale("de_DE.UTF-8"), Some(Lang::En));
        assert_eq!(parse_posix_locale("C.UTF-8"), None);
        assert_eq!(parse_posix_locale("POSIX"), None);
        assert_eq!(parse_posix_locale("C:ko_KR:en_US"), Some(Lang::Ko));
    }

    #[test]
    fn tr_and_thread_local_test_override_work_cleanly() {
        assert_eq!(tr_for(Lang::En, "Connect", "연결"), "Connect");
        assert_eq!(tr_for(Lang::Ko, "Connect", "연결"), "연결");

        with_test_lang(Lang::En, || {
            assert_eq!(current_lang(), Lang::En);
            assert_eq!(current_lang().speech_locale(), "en-US");
            assert_eq!(tr("Settings", "설정"), "Settings");
        });
        with_test_lang(Lang::Ko, || {
            assert_eq!(current_lang(), Lang::Ko);
            assert_eq!(current_lang().speech_locale(), "ko-KR");
            assert_eq!(tr("Settings", "설정"), "설정");
        });
    }
}
