//! Portuguese and English. Each string is written in both languages where
//! it's used, with `tr!` here and `L.t` in the .slint files, so there are no
//! catalogs to keep in sync.

use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

static ENGLISH: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// Follow Windows' display language.
    #[default]
    System,
    Portuguese,
    English,
}

impl Language {
    /// Position in the settings selector.
    pub fn index(self) -> i32 {
        match self {
            Language::System => 0,
            Language::Portuguese => 1,
            Language::English => 2,
        }
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Language::Portuguese,
            2 => Language::English,
            _ => Language::System,
        }
    }

    fn is_english(self) -> bool {
        match self {
            Language::System => !system_is_portuguese(),
            Language::Portuguese => false,
            Language::English => true,
        }
    }
}

/// Any Portuguese display language gets Portuguese; everything else English.
fn system_is_portuguese() -> bool {
    const LANG_PORTUGUESE: u16 = 0x16;
    let lang = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
    lang & 0x3ff == LANG_PORTUGUESE
}

/// Make `language` the one `tr!` picks; returns whether that is English.
pub fn select(language: Language) -> bool {
    let english = language.is_english();
    ENGLISH.store(english, Ordering::Relaxed);
    english
}

pub fn english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}

/// `tr!("Olá, {name}", "Hello, {name}")`: a `String` in the current
/// language. Both take the same format arguments.
#[macro_export]
macro_rules! tr {
    ($pt:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if $crate::i18n::english() { format!($en $(, $arg)*) } else { format!($pt $(, $arg)*) }
    };
}
