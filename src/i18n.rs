//! UI language. Follows the Windows display language unless overridden from the menu;
//! the override is stored in HKCU\Software\TaskbarMonitor\Language ("en", "vi" or "zh-TW").

use std::sync::atomic::{AtomicU8, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Globalization::GetUserDefaultUILanguage;

use crate::overlay::{read_string, write_string};

/// `tr!("English", "Tiếng Việt", "繁體中文")`: pick the string for the current UI language.
macro_rules! tr {
    ($en:expr, $vi:expr, $zh:expr $(,)?) => {
        match $crate::i18n::lang() {
            $crate::i18n::Lang::En => $en,
            $crate::i18n::Lang::Vi => $vi,
            $crate::i18n::Lang::ZhTw => $zh,
        }
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En,
    Vi,
    ZhTw,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Auto,
    En,
    Vi,
    ZhTw,
}

const VALUE: PCWSTR = w!("Language");
const LANG_VIETNAMESE: u16 = 0x2a;
const LANG_CHINESE: u16 = 0x04;
/// Sublanguages of Chinese that use Traditional characters: Taiwan, Hong Kong, Macao.
const TRADITIONAL: [u16; 3] = [0x0404, 0x0c04, 0x1404];

static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn lang() -> Lang {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Lang::Vi,
        2 => Lang::ZhTw,
        _ => Lang::En,
    }
}

pub fn init() {
    apply(choice());
}

fn apply(c: Choice) {
    let l = match c {
        Choice::En => Lang::En,
        Choice::Vi => Lang::Vi,
        Choice::ZhTw => Lang::ZhTw,
        Choice::Auto => system(),
    };
    CURRENT.store(l as u8, Ordering::Relaxed);
}

fn system() -> Lang {
    let id = unsafe { GetUserDefaultUILanguage() };
    // Low 10 bits of a LANGID are the primary language
    match id & 0x3ff {
        LANG_VIETNAMESE => Lang::Vi,
        LANG_CHINESE if TRADITIONAL.contains(&id) => Lang::ZhTw,
        _ => Lang::En,
    }
}

pub fn choice() -> Choice {
    match read_string(VALUE).as_str() {
        "en" => Choice::En,
        "vi" => Choice::Vi,
        "zh-TW" => Choice::ZhTw,
        _ => Choice::Auto,
    }
}

pub fn set_choice(c: Choice) {
    // Auto deletes the value
    let code = match c {
        Choice::Auto => "",
        Choice::En => "en",
        Choice::Vi => "vi",
        Choice::ZhTw => "zh-TW",
    };
    write_string(VALUE, code);
    apply(c);
}
