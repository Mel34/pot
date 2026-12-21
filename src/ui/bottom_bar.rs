use crate::commander_ui::keys;
use ratatui::{layout::Rect, Frame};


#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ActivePane {
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RightPaneMode {
    Patches,
    BuildLog,
}

pub fn draw_bottom_bar(
    f: &mut Frame,
    area: Rect,
    active_pane: ActivePane,
    right_mode: RightPaneMode,
    enter_label: &str,
) {
    let f_keys = match (active_pane, right_mode) {
        (ActivePane::Left, _) => vec![
            (keys::label(keys::HELP), "Help"),
            ("Enter", enter_label),
            (keys::label(keys::ACTION), "Cook"),
            (keys::label(keys::VIEW), "Log"),
            (keys::label(keys::REFRESH), "Refresh"),
            (keys::label(keys::REMOVE_OR_ABORT), "Abort"),
            (keys::label(keys::SPECIAL), "Reset"),
            (keys::label(keys::QUIT), "Quit"),
        ],
        (ActivePane::Right, RightPaneMode::Patches) => vec![
            (keys::label(keys::HELP), "Help"),
            ("Space", "Select"),
            ("Enter", "Verify"),
            (keys::label(keys::ACTION), "VerAll"),
            (keys::label(keys::VIEW), "Log"),
            (keys::label(keys::REFRESH), "Refresh"),
            (keys::label(keys::REMOVE_OR_ABORT), "Abort"),
            (keys::label(keys::SPECIAL), "Reset"),
            (keys::label(keys::QUIT), "Quit"),
        ],
        (ActivePane::Right, RightPaneMode::BuildLog) => vec![
            (keys::label(keys::HELP), "Help"),
            ("Space", "AutoScroll"),
            (keys::label(keys::VIEW), "Patches"),
            (keys::label(keys::REFRESH), "Refresh"),
            (keys::label(keys::REMOVE_OR_ABORT), "Abort"),
            (keys::label(keys::QUIT), "Quit"),
        ],
    };

    crate::commander_ui::draw_shortcuts(f, area, &f_keys, false);
}
