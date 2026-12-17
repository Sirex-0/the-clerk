//! Search commands that actually exist in the current PDF workspace.
//! Selecting a result only activates a tool; it never changes or writes a PDF.

use eframe::egui::{
    self, vec2, Align, Align2, Button, Color32, FontId, Id, Key, Modifiers, RichText, ScrollArea,
    Sense, Stroke, StrokeKind, TextEdit, Ui, WidgetInfo, WidgetType,
};

use super::{Tool, ACCENT, INK, LINE, MUTED, SELECTED};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SearchAction {
    Tool(Tool),
    EditTextOnPage,
}

struct Command {
    action: SearchAction,
    title: &'static str,
    group: &'static str,
    keywords: &'static str,
}

macro_rules! command {
    ($tool:ident, $title:literal, $group:literal, $keywords:literal) => {
        Command {
            action: SearchAction::Tool(Tool::$tool),
            title: $title,
            group: $group,
            keywords: $keywords,
        }
    };
}

const COMMANDS: &[Command] = &[
    Command {
        action: SearchAction::EditTextOnPage,
        title: "Edit text on page",
        group: "Edit",
        keywords: "direct click type inline existing words sentence wysiwyg",
    },
    command!(
        Replace,
        "Find & Replace",
        "Edit",
        "search text change words"
    ),
    command!(
        Select,
        "Organize pages",
        "Organize",
        "reorder rearrange extract remove delete split"
    ),
    command!(
        Word,
        "PDF to Word",
        "Convert",
        "export convert docx doc text"
    ),
    command!(
        Ocr,
        "Make searchable (OCR)",
        "Tools",
        "scan image recognize recognition text searchable"
    ),
    command!(
        Optimize,
        "Optimize PDF",
        "Tools",
        "compress reduce smaller size shrink"
    ),
    command!(Merge, "Merge PDFs", "Organize", "combine join append files"),
    command!(
        Rotate,
        "Rotate pages",
        "Organize",
        "turn straighten clockwise orientation"
    ),
    command!(Crop, "Crop pages", "Organize", "trim borders margins edges"),
    command!(
        Number,
        "Page numbers",
        "Organize",
        "number pagination footer"
    ),
    command!(Watermark, "Watermark", "Edit", "stamp overlay draft text"),
    command!(Signature, "Typed signature", "Edit", "sign stamp name"),
    command!(
        Excel,
        "PDF to Excel",
        "Convert",
        "export spreadsheet convert xlsx table"
    ),
    command!(
        Slides,
        "PDF to PowerPoint",
        "Convert",
        "export slides convert pptx presentation"
    ),
    command!(
        Jpg,
        "PDF to JPG",
        "Convert",
        "export convert jpeg picture image"
    ),
    command!(
        Html,
        "PDF to HTML",
        "Convert",
        "export convert webpage text"
    ),
    command!(
        Compare,
        "Compare PDFs",
        "Tools",
        "difference original changes versions review"
    ),
    command!(
        Batch,
        "Batch processing",
        "Tools",
        "many multiple queue files actions"
    ),
    command!(Protect, "Protect PDF", "Protect", "encrypt password lock"),
    command!(
        Unlock,
        "Unlock PDF",
        "Protect",
        "decrypt remove password lock"
    ),
    command!(
        Redact,
        "Redact area",
        "Protect",
        "hide remove sensitive flatten rectangle"
    ),
];

fn matching(query: &str) -> Vec<&'static Command> {
    let normalized: String = query
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();
    let words: Vec<_> = normalized.split_whitespace().collect();
    if words.is_empty() {
        return COMMANDS.iter().collect();
    }
    let phrase = words.join(" ");
    let mut matches: Vec<_> = COMMANDS
        .iter()
        .filter_map(|command| {
            let name = command.title.to_ascii_lowercase();
            let group = command.group.to_ascii_lowercase();
            words
                .iter()
                .all(|word| {
                    name.contains(word) || group.contains(word) || command.keywords.contains(word)
                })
                .then(|| {
                    let quality = if name == phrase {
                        0
                    } else if name.starts_with(&phrase) {
                        1
                    } else if words.iter().all(|word| name.contains(word)) {
                        2
                    } else {
                        3
                    };
                    (quality, command)
                })
        })
        .collect();
    matches.sort_by_key(|(quality, _)| *quality);
    matches.into_iter().map(|(_, command)| command).collect()
}

#[derive(Default)]
pub(super) struct ToolSearch {
    query: String,
    selected: usize,
    open_id: Option<Id>,
    focus_field: bool,
}

impl ToolSearch {
    pub(super) fn close(&mut self, ctx: &egui::Context) {
        if let Some(popup) = self.open_id.take() {
            ctx.memory_mut(|memory| {
                if memory.is_popup_open(popup) {
                    memory.close_popup();
                }
                memory.surrender_focus(popup.with("search field"));
            });
        }
        self.query.clear();
        self.selected = 0;
        self.focus_field = false;
    }

    pub(super) fn show(&mut self, ui: &mut Ui, enabled: bool) -> Option<SearchAction> {
        let shortcut = if cfg!(target_os = "macos") {
            "Command+K"
        } else {
            "Ctrl+K"
        };
        let anchor = ui
            .add_enabled(enabled, Button::new("Search tools").corner_radius(6))
            .on_hover_text(format!("Find a PDF command ({shortcut})"));

        if !enabled {
            self.close(ui.ctx());
            return None;
        }
        let popup = ui.make_persistent_id("clerk-document-commands");
        if self.open_id.is_some_and(|id| id != popup) {
            self.close(ui.ctx());
        }
        let opened = ui.memory(|memory| memory.is_popup_open(popup));
        let toggle =
            anchor.clicked() || ui.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::K));
        let escape =
            opened && ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape));
        if escape || (opened && toggle) {
            self.close(ui.ctx());
            anchor.request_focus();
            return None;
        }
        if toggle {
            self.selected = 0;
            self.query.clear();
            self.focus_field = true;
            self.open_id = Some(popup);
            ui.memory_mut(|memory| memory.open_popup(popup));
        }
        let screen = ui.ctx().screen_rect();
        let width = (screen.width() - 28.0).clamp(160.0, 340.0);
        let height = (screen.bottom() - anchor.rect.bottom() - 105.0).clamp(95.0, 275.0);
        let chosen = egui::popup::popup_below_widget(
            ui,
            popup,
            &anchor,
            egui::popup::PopupCloseBehavior::CloseOnClickOutside,
            |ui| self.contents(ui, popup, width, height),
        )
        .flatten();
        if chosen.is_some() || !ui.memory(|memory| memory.is_popup_open(popup)) {
            self.close(ui.ctx());
        }
        chosen
    }

    fn contents(
        &mut self,
        ui: &mut Ui,
        popup: Id,
        width: f32,
        height: f32,
    ) -> Option<SearchAction> {
        ui.set_width(width);
        ui.label(RichText::new("Find a document tool").color(INK).strong());
        let field = popup.with("search field");
        // The invisible sizing pass seeds focus. Keep the request pending
        // through the first visible frame, when the field starts receiving it.
        if self.focus_field {
            ui.memory_mut(|memory| {
                if !memory.has_focus(field) {
                    memory.request_focus(field);
                }
                memory.set_focus_lock_filter(
                    field,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        ..Default::default()
                    },
                );
            });
            self.focus_field = ui.is_sizing_pass();
        }
        let focused = ui.memory(|memory| memory.has_focus(field));
        let (up, down, enter) = if focused {
            ui.input_mut(|input| {
                (
                    input.consume_key(Modifiers::NONE, Key::ArrowUp),
                    input.consume_key(Modifiers::NONE, Key::ArrowDown),
                    input.consume_key(Modifiers::NONE, Key::Enter),
                )
            })
        } else {
            (false, false, false)
        };
        // egui can assign directional focus after widgets are drawn. Preserve
        // the filter as the keyboard owner for a popup-driven arrow selection.
        self.focus_field |= up || down;
        let response = ui.add(
            TextEdit::singleline(&mut self.query)
                .id(field)
                .hint_text("Try convert, crop, or OCR")
                .return_key(None)
                .char_limit(120)
                .margin(7),
        );
        let query_changed = response.changed();
        if query_changed {
            self.selected = 0;
        }

        ui.add_space(4.0);
        let matches = matching(&self.query);
        if matches.is_empty() {
            ui.label(RichText::new("No tools match. Try another name.").color(MUTED));
            ui.label(RichText::new("Esc Close").small().color(MUTED));
            return None;
        }
        self.selected = self.selected.min(matches.len() - 1);
        if up {
            self.selected = self.selected.saturating_sub(1);
        }
        if down {
            self.selected = (self.selected + 1).min(matches.len() - 1);
        }
        if enter {
            return Some(matches[self.selected].action);
        }

        let mut picked = None;
        ScrollArea::vertical()
            .id_salt(popup.with("matches"))
            .max_height(height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for (index, command) in matches.into_iter().enumerate() {
                    let response = result_row(ui, command, index == self.selected);
                    if response.gained_focus()
                        || ((query_changed || up || down) && index == self.selected)
                    {
                        response.scroll_to_me(Some(Align::Center));
                    }
                    if response.clicked() {
                        picked = Some(command.action);
                    }
                }
            });
        ui.add_space(3.0);
        ui.label(
            RichText::new("Up / Down: Select   Enter: Open   Esc: Close")
                .small()
                .color(MUTED),
        );
        picked
    }
}

fn result_row(ui: &mut Ui, command: &Command, selected: bool) -> egui::Response {
    // Use a stable ID even when previous commands disappear while filtering.
    let id = ui.make_persistent_id(command.title);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
    let response = ui.interact(rect, id, Sense::click());
    response.widget_info(|| {
        WidgetInfo::labeled(
            WidgetType::Button,
            ui.is_enabled(),
            format!("{} ({})", command.title, command.group),
        )
    });
    let paint = ui.painter();
    let highlighted = selected || response.hovered() || response.has_focus();
    let fill = if highlighted {
        SELECTED
    } else {
        Color32::WHITE
    };
    paint.rect_filled(rect, 6, fill);
    if response.has_focus() {
        paint.rect_stroke(rect, 6, Stroke::new(1.0_f32, ACCENT), StrokeKind::Inside);
    } else if selected || response.hovered() {
        paint.rect_stroke(rect, 6, Stroke::new(1.0_f32, LINE), StrokeKind::Inside);
    }
    paint.text(
        rect.left_center() + vec2(9.0, 0.0),
        Align2::LEFT_CENTER,
        command.title,
        FontId::proportional(14.0),
        if selected { ACCENT } else { INK },
    );
    if rect.width() >= 240.0 {
        paint.text(
            rect.right_center() - vec2(9.0, 0.0),
            Align2::RIGHT_CENTER,
            command.group,
            FontId::proportional(12.0),
            MUTED,
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, CentralPanel, Event, RawInput, Rect};

    fn frame(
        ctx: &egui::Context,
        search: &mut ToolSearch,
        enabled: bool,
        modifiers: Modifiers,
        events: Vec<Event>,
    ) -> Option<SearchAction> {
        let mut action = None;
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(720.0, 520.0))),
                modifiers,
                events,
                ..Default::default()
            },
            |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    action = search.show(ui, enabled);
                });
            },
        );
        action
    }

    fn press(
        ctx: &egui::Context,
        search: &mut ToolSearch,
        enabled: bool,
        key: Key,
        modifiers: Modifiers,
    ) -> Option<SearchAction> {
        let event = |pressed| Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        };
        let picked = frame(ctx, search, enabled, modifiers, vec![event(true)]);
        frame(ctx, search, enabled, Modifiers::NONE, vec![event(false)]);
        picked
    }

    #[test]
    fn filters_existing_tools_by_title_and_synonym_only() {
        for (query, expected) in [
            ("pdf-to-word", SearchAction::Tool(Tool::Word)),
            ("spreadsheet", SearchAction::Tool(Tool::Excel)),
            ("remove password", SearchAction::Tool(Tool::Unlock)),
            ("wysiwyg", SearchAction::EditTextOnPage),
            ("scan recognize", SearchAction::Tool(Tool::Ocr)),
        ] {
            assert!(
                matching(query)
                    .first()
                    .is_some_and(|c| c.action == expected),
                "wrong first result for {query}"
            );
        }
        assert!(matching("remote cloud sync").is_empty());
    }

    #[test]
    fn shortcut_focuses_filter_and_enter_selects_only_a_tool() {
        let ctx = egui::Context::default();
        let mut search = ToolSearch::default();
        frame(&ctx, &mut search, true, Modifiers::NONE, vec![]);
        assert!(press(&ctx, &mut search, true, Key::K, Modifiers::COMMAND).is_none());
        assert!(search.open_id.is_some());
        frame(
            &ctx,
            &mut search,
            true,
            Modifiers::NONE,
            vec![Event::Text("spreadsheet".into())],
        );
        assert_eq!(search.query, "spreadsheet");
        assert!(matches!(
            press(&ctx, &mut search, true, Key::Enter, Modifiers::NONE),
            Some(SearchAction::Tool(Tool::Excel))
        ));
        assert!(search.open_id.is_none());
    }

    #[test]
    fn arrow_navigation_escape_and_disabled_context_are_respected() {
        let ctx = egui::Context::default();
        let mut search = ToolSearch::default();
        frame(&ctx, &mut search, true, Modifiers::NONE, vec![]);
        press(&ctx, &mut search, true, Key::K, Modifiers::COMMAND);
        press(&ctx, &mut search, true, Key::ArrowDown, Modifiers::NONE);
        assert_eq!(search.selected, 1);
        assert!(
            ctx.memory(|m| m.has_focus(search.open_id.unwrap().with("search field"))),
            "filter lost focus after Down: {:?}",
            ctx.memory(|m| m.focused())
        );
        assert!(matches!(
            press(&ctx, &mut search, true, Key::Enter, Modifiers::NONE),
            Some(SearchAction::Tool(Tool::Replace))
        ));
        press(&ctx, &mut search, true, Key::K, Modifiers::COMMAND);
        assert!(search.open_id.is_some());
        assert!(press(&ctx, &mut search, true, Key::Escape, Modifiers::NONE).is_none());
        assert!(search.open_id.is_none());
        assert!(press(&ctx, &mut search, false, Key::K, Modifiers::COMMAND).is_none());
        assert!(search.open_id.is_none());
    }
}
