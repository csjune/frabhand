//! Only translate UI labels, never prompts, user-provided commands, or model output.
use std::{collections::HashMap, sync::LazyLock};

static KOREAN: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../ko.json")).expect("invalid Korean UI dictionary")
});

#[derive(Clone, Copy, Default)]
pub(super) enum Language {
    #[default]
    English,
    Korean,
}

impl Language {
    pub fn from_setting(language: &serde_json::Value) -> Self {
        if language == "ko" {
            Self::Korean
        } else {
            Self::English
        }
    }

    pub fn message(self, text: &str) -> String {
        if let Some((key, value)) = text.split_once(": ")
            && matches!(
                key,
                "Language"
                    | "Theme"
                    | "Model questions"
                    | "Thinking"
                    | "Effort"
                    | "Model"
                    | "Prevent sleep"
                    | "Context animation"
            )
        {
            return format!("{}: {value}", self.label(key));
        }
        text.to_owned()
    }

    pub fn label(self, name: &str) -> &str {
        match self {
            Self::English => name,
            Self::Korean => KOREAN.get(name).map_or(name, String::as_str),
        }
    }
}

#[test]
fn all_builtin_commands_and_shortcuts_have_korean_help() {
    let ui = Language::from_setting(&serde_json::json!("ko"));
    for text in super::layout::COMMANDS
        .iter()
        .map(|c| c.2)
        .chain(super::layout::SHORTCUTS.iter().map(|shortcut| shortcut.1))
    {
        assert_ne!(ui.label(text), text);
        assert_eq!(Language::English.label(text), text);
    }
    let (lines, _) = super::layout::shortcut_page(45, 7, 0, ui);
    assert!(lines[0].contains("명령어"));
    assert!(lines.iter().all(|line| super::layout::cells(line) <= 45));
}
