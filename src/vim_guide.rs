//! The Vim guide (Settings → Vim Guide, or `:help`): how modal editing
//! works, every Vim key Vex understands, and short recipes for everyday
//! tasks. Searchable with the settings search box.

use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Painter, Rect, RichText, Sense, Stroke, Ui};

use crate::theme;
use crate::vim::Mode;

/// Keys are written as space-separated caps: "d w" is d then w, "Ctrl+r" one
/// chord, "{motion}" a placeholder, "or" / "then" plain words between.
struct Group {
    title: &'static str,
    entries: &'static [(&'static str, &'static str)],
}

const GROUPS: &[Group] = &[
    Group {
        title: "Switching modes",
        entries: &[
            ("i", "Insert before the cursor"),
            ("a", "Insert after the cursor ($ a: at the line's end)"),
            ("I", "Insert at the start of the line"),
            ("A", "Insert at the end of the line, from anywhere"),
            ("o", "New line below, and insert"),
            ("O", "New line above, and insert"),
            ("v", "Visual: select characters"),
            ("V", "Visual Line: select whole lines"),
            (":", "Command line (:w, :q, :%s...)"),
            ("Esc or Ctrl+[", "Back to Normal mode"),
        ],
    },
    Group {
        title: "Moving around",
        entries: &[
            ("h j k l", "Left, down, up, right (arrows work too)"),
            ("w b", "Next / previous word"),
            ("e", "End of the word"),
            ("W B E", "Same, but words include punctuation"),
            ("0 ^ $", "Line start / first character / line end"),
            ("g g", "First line of the file"),
            ("G", "Last line"),
            ("4 2 G", "Line 42 (or :42)"),
            ("{ }", "Previous / next blank line"),
            ("%", "Matching bracket"),
            ("f x", "Jump to the next x on the line"),
            ("t x", "Jump to just before the next x"),
            ("F x T x", "Same, backwards"),
            ("; ,", "Repeat the last f / t, forward / back"),
            ("Ctrl+d Ctrl+u", "Half a page down / up"),
            ("Ctrl+f Ctrl+b", "A page down / up"),
        ],
    },
    Group {
        title: "Editing",
        entries: &[
            ("x", "Delete the character under the cursor"),
            ("X", "Delete the character before it"),
            ("r x", "Replace the character with x"),
            ("~", "Switch upper / lower case"),
            ("J", "Join the next line onto this one"),
            ("d d", "Delete the line"),
            ("D", "Delete to the end of the line"),
            ("c c or S", "Change the line (clear it and insert)"),
            ("C", "Change to the end of the line"),
            ("s", "Change one character"),
            ("y y or Y", "Copy (yank) the line"),
            ("p P", "Paste after / before the cursor"),
            ("> > < <", "Indent / unindent the line"),
            ("u", "Undo"),
            ("Ctrl+r", "Redo"),
            (".", "Repeat the last change"),
            ("Ctrl+Backspace", "Delete the word before the cursor"),
            ("Ctrl+Delete", "Delete the word after the cursor"),
        ],
    },
    Group {
        title: "Operators: verb + motion",
        entries: &[
            ("d {motion}", "Delete"),
            ("c {motion}", "Change: delete, then insert"),
            ("y {motion}", "Copy (yank)"),
            ("> {motion} <", "Indent / unindent"),
            ("d w", "Delete to the next word"),
            ("d $", "Delete to the end of the line"),
            ("d 3 w", "Delete three words"),
            ("c 2 w", "Change two words"),
            ("d t )", "Delete up to the next )"),
            ("d G", "Delete to the end of the file"),
            ("> }", "Indent to the next blank line"),
            ("y g g", "Copy to the top of the file"),
        ],
    },
    Group {
        title: "Text objects (after d, c, y or v)",
        entries: &[
            ("i w a w", "A word (a w takes the space after it)"),
            ("i \" a \"", "Inside / around double quotes"),
            ("i ' a '", "Inside / around single quotes"),
            ("i ` a `", "Inside / around backticks"),
            ("i ( a (", "Inside / around ( ), also i b"),
            ("i [ a [", "Inside / around [ ]"),
            ("i { a {", "Inside / around { }, also i B"),
            ("i < a <", "Inside / around < >"),
            ("c i \"", "Change what's in the quotes"),
            ("d a (", "Delete the parentheses and what's in them"),
            ("y i w", "Copy the word"),
        ],
    },
    Group {
        title: "Visual mode",
        entries: &[
            ("v or V", "Start selecting (by character / line)"),
            ("{motion}", "Grow the selection"),
            ("i w i (", "Select a text object"),
            ("o", "Jump to the other end of the selection"),
            ("d or x", "Delete the selection"),
            ("y", "Copy it"),
            ("c", "Change it"),
            ("> <", "Indent / unindent it"),
            ("U u ~", "Upper / lower / switch case"),
            ("J", "Join the lines"),
            ("Esc", "Stop selecting"),
        ],
    },
    Group {
        title: "Search and replace",
        entries: &[
            ("/ text Enter", "Search forward"),
            ("? text Enter", "Search backward"),
            ("n N", "Next / previous match"),
            ("* #", "Search for the word under the cursor"),
            (":noh", "Clear the search highlight"),
            (":s/old/new/", "Replace the first on this line"),
            (":s/old/new/g", "Replace all on this line"),
            (":%s/old/new/g", "Replace all in the file"),
            ("\\( \\) and \\1", "Regex groups, used in the replacement"),
        ],
    },
    Group {
        title: "Insert mode",
        entries: &[
            ("Esc", "Back to Normal mode"),
            ("Ctrl+w or Ctrl+Backspace", "Delete the word before the cursor"),
            ("Ctrl+Delete", "Delete the word after the cursor"),
            ("Ctrl+u", "Delete back to the start of the line"),
            ("Tab", "Indent"),
        ],
    },
    Group {
        title: "Counts",
        entries: &[
            ("3 j", "Down three lines"),
            ("5 x", "Delete five characters"),
            ("2 d d", "Delete two lines"),
            ("3 p", "Paste three times"),
        ],
    },
    Group {
        title: "Files, tabs and splits",
        entries: &[
            (":w", "Save (:w name saves as name)"),
            (":wa", "Save all"),
            (":q", "Close the file"),
            (":q!", "Close without saving"),
            (":wq or :x or Z Z", "Save and close"),
            (":qa", "Close everything"),
            (":e path", "Open a file"),
            ("g t g T", "Next / previous tab (also :bn :bp)"),
            (":vsp or Ctrl+w v", "Split the editor"),
            ("Ctrl+w h Ctrl+w l", "Go to the left / right split"),
            ("Ctrl+w w", "Go to the next split"),
            ("Ctrl+w q", "Close this split"),
            (":only or Ctrl+w o", "Close the other splits"),
        ],
    },
    Group {
        title: "Problems",
        entries: &[
            ("] d", "Next problem (error, warning) in the file"),
            ("[ d", "Previous problem"),
        ],
    },
    Group {
        title: "Vex commands",
        entries: &[
            (":terminal", "Open or close the terminal"),
            (":files", "Go to File"),
            (":sidebar", "Show or hide the sidebar"),
            (":keys", "Keyboard Shortcuts and mappings"),
            (":settings", "This page"),
            (":colorscheme name", "Switch theme"),
            (":set number", "Change a setting (:set to list them)"),
            (":help", "This guide"),
        ],
    },
    Group {
        title: "Making Vim yours",
        entries: &[
            (":nnoremap <Space>w :w<CR>", "Map keys in Normal mode"),
            (":inoremap jk <Esc>", "Map keys in Insert mode"),
            (":let mapleader = \" \"", "Set the <Leader> key"),
            (":map", "List your mappings"),
            ("init.vex", "Commands run at startup, like a .vimrc"),
        ],
    },
];

/// "How do I..." recipes: the task, then the keys.
const RECIPES: &[(&str, &str)] = &[
    ("Delete a line", "d d"),
    ("Delete three lines", "3 d d"),
    ("Duplicate a line", "y y p"),
    ("Move a line down", "d d p"),
    ("Change a word", "c i w"),
    ("Change the text in quotes", "c i \""),
    ("Empty a pair of parentheses", "d i ("),
    ("Type at the end of the line", "A"),
    ("Type after the cursor", "a"),
    ("Delete to the end of the line", "D"),
    ("Uppercase a word", "v i w U"),
    ("Indent a few lines", "V j j >"),
    ("Join two lines", "J"),
    ("Jump to the matching bracket", "%"),
    ("Go to line 120", ":120 Enter"),
    ("Replace every foo with bar", ":%s/foo/bar/g"),
    ("Search for a word", "/ word Enter"),
    ("Undo, and redo", "u Ctrl+r"),
    ("Do the last edit again", "."),
    ("Save and close", ":wq"),
];

fn matches(search: &str, a: &str, b: &str) -> bool {
    search.is_empty() || a.to_lowercase().contains(search) || b.to_lowercase().contains(search)
}

/// Whether anything in the guide matches the settings search.
pub fn any_match(search: &str) -> bool {
    "vim guide help".contains(search)
        || GROUPS.iter().any(|g| g.entries.iter().any(|(k, w)| matches(search, k, w)))
        || RECIPES.iter().any(|(t, k)| matches(search, t, k))
}

/// Draw keys ("d i w", "Ctrl+w v") as keycaps from `x`; returns the right edge.
fn keycaps(p: &Painter, mut x: f32, y: f32, keys: &str) -> f32 {
    let pal = theme::p();
    for token in keys.split(' ').filter(|t| !t.is_empty()) {
        if matches!(token, "or" | "then" | "and") {
            let r = p.text(pos2(x + 1.0, y), Align2::LEFT_CENTER, token, FontId::proportional(11.5), pal.text_muted);
            x = r.right() + 5.0;
            continue;
        }
        if token.starts_with('{') && token.ends_with('}') {
            // A placeholder: dashed-looking, no cap.
            let g = p.layout_no_wrap(token[1..token.len() - 1].to_string(), FontId::proportional(11.5), pal.accent);
            let chip = Rect::from_min_size(pos2(x, y - 9.0), vec2(g.size().x + 12.0, 18.0));
            p.rect(chip, CornerRadius::same(4), pal.accent.gamma_multiply(0.12), Stroke::new(1.0, pal.accent.gamma_multiply(0.5)), egui::StrokeKind::Inside);
            p.galley(chip.center() - g.size() / 2.0, g, pal.accent);
            x = chip.right() + 4.0;
            continue;
        }
        // Ex commands and words stay whole; chords split into caps.
        let caps: Vec<&str> =
            if token.len() > 1 && token.contains('+') && !token.starts_with(':') { token.split('+').collect() } else { vec![token] };
        for (i, cap) in caps.iter().enumerate() {
            if i > 0 {
                let r = p.text(pos2(x, y), Align2::LEFT_CENTER, "+", FontId::proportional(10.5), pal.text_muted);
                x = r.right() + 2.0;
            }
            let font = if cap.chars().count() == 1 { FontId::monospace(12.5) } else { FontId::monospace(11.5) };
            let g = p.layout_no_wrap(cap.to_string(), font, pal.text_bright);
            let w = (g.size().x + 10.0).max(20.0);
            let chip = Rect::from_min_size(pos2(x, y - 10.0), vec2(w, 20.0));
            // A keycap: a lip along the bottom edge.
            p.rect_filled(chip.translate(vec2(0.0, 1.5)), CornerRadius::same(4), pal.border);
            p.rect(chip, CornerRadius::same(4), pal.input_bg, Stroke::new(1.0, pal.border), egui::StrokeKind::Inside);
            p.galley(chip.center() - g.size() / 2.0, g, pal.text_bright);
            x = chip.right() + 3.0;
        }
        x += 3.0;
    }
    x
}

fn keys_width(ui: &Ui, keys: &str) -> f32 {
    // Lay out off-screen to measure.
    let p = ui.painter().with_clip_rect(Rect::NOTHING);
    keycaps(&p, 0.0, 0.0, keys)
}

/// The guide. `search` filters it; `positional` notes that keys follow QWERTY
/// positions.
pub fn show(ui: &mut Ui, search: &str, positional: bool) {
    let p = theme::p();
    let width = ui.available_width();
    if search.is_empty() {
        ui.label(
            RichText::new(
                "Vim is a modal editor: in Normal mode keys move and edit, in Insert mode they type. \
                 You spend most of your time in Normal mode and dip into Insert mode to type text.",
            )
            .color(p.text_ui),
        );
        ui.add_space(10.0);
        modes_diagram(ui, width);
        ui.add_space(14.0);
        grammar_card(ui, width);
        if positional {
            ui.add_space(8.0);
            ui.label(
                RichText::new("Vim keys by position is on: press the key where the one shown sits on a US QWERTY keyboard.")
                    .size(12.0)
                    .color(p.warning),
            );
        }
        ui.add_space(18.0);
    }

    // How do I...
    let recipes: Vec<&(&str, &str)> = RECIPES.iter().filter(|(t, k)| matches(search, t, k)).collect();
    if !recipes.is_empty() {
        heading(ui, "How do I…");
        two_columns(ui, width, &recipes.iter().map(|(t, k)| (*k, *t)).collect::<Vec<_>>(), true);
        ui.add_space(14.0);
    }
    for g in GROUPS {
        let entries: Vec<(&str, &str)> = g.entries.iter().filter(|(k, w)| matches(search, k, w)).copied().collect();
        if entries.is_empty() {
            continue;
        }
        heading(ui, g.title);
        two_columns(ui, width, &entries, false);
        ui.add_space(14.0);
    }
}

fn heading(ui: &mut Ui, title: &str) {
    let p = theme::p();
    ui.label(RichText::new(title).size(14.5).strong().color(p.text_bright));
    ui.add_space(2.0);
}

/// Rows of keys and what they do, in two columns when there's room.
/// `task_first`: recipes read "task → keys".
fn two_columns(ui: &mut Ui, width: f32, entries: &[(&str, &str)], task_first: bool) {
    let p = theme::p();
    let cols = if width >= 640.0 { 2 } else { 1 };
    let gap = 24.0;
    let col_w = (width - gap * (cols - 1) as f32) / cols as f32;
    let rows = entries.len().div_ceil(cols);
    const ROW_H: f32 = 30.0;
    let (rect, _) = ui.allocate_exact_size(vec2(width, rows as f32 * ROW_H), Sense::hover());
    // Keys get a column wide enough for the widest in this group (within reason).
    let key_col = if task_first {
        0.0
    } else {
        entries.iter().map(|(k, _)| keys_width(ui, k)).fold(0.0, f32::max).clamp(60.0, col_w * 0.55) + 14.0
    };
    let painter = ui.painter();
    for (i, (keys, what)) in entries.iter().enumerate() {
        let (col, row) = (i / rows, i % rows);
        let r = Rect::from_min_size(pos2(rect.left() + col as f32 * (col_w + gap), rect.top() + row as f32 * ROW_H), vec2(col_w, ROW_H));
        if row % 2 == 0 {
            painter.rect_filled(r.shrink2(vec2(0.0, 1.0)), CornerRadius::same(5), p.list_hover.gamma_multiply(0.55));
        }
        let y = r.center().y;
        if task_first {
            let kw = keys_width(ui, keys);
            let text_right = r.right() - kw - 16.0;
            let g = painter.layout_no_wrap(what.to_string(), FontId::proportional(13.0), p.text_ui);
            painter.with_clip_rect(Rect::from_min_max(r.min, pos2(text_right, r.bottom()))).galley(pos2(r.left() + 10.0, y - g.size().y / 2.0), g, p.text_ui);
            keycaps(painter, r.right() - kw - 6.0, y, keys);
        } else {
            let right = keycaps(&painter.with_clip_rect(Rect::from_min_max(r.min, pos2(r.left() + key_col, r.bottom()))), r.left() + 8.0, y, keys);
            let text_x = (r.left() + key_col).max(right + 6.0);
            let g = painter.layout_no_wrap(what.to_string(), FontId::proportional(13.0), p.text_ui);
            painter.with_clip_rect(r.shrink2(vec2(4.0, 0.0))).galley(pos2(text_x, y - g.size().y / 2.0), g, p.text_ui);
        }
    }
}

/// NORMAL on the left; INSERT, VISUAL and COMMAND to the right, each with
/// the keys that go there and the key that comes back.
fn modes_diagram(ui: &mut Ui, width: f32) {
    let p = theme::p();
    let w = width.min(720.0);
    let row_h = 38.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, row_h * 3.0 + 24.0), Sense::hover());
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(8), p.list_hover.gamma_multiply(0.4), Stroke::new(1.0, p.border), egui::StrokeKind::Inside);
    let pill = |c: egui::Pos2, label: &str, mode: Mode| {
        let r = Rect::from_center_size(c, vec2(92.0, 26.0));
        painter.rect_filled(r, CornerRadius::same(13), theme::mode_color(mode));
        painter.text(c, Align2::CENTER_CENTER, label, FontId::proportional(11.5), Color32::WHITE);
        r
    };
    let normal = pill(pos2(rect.left() + 70.0, rect.center().y), "NORMAL", Mode::Normal);
    // A trunk out of NORMAL, branching into one row per mode.
    let trunk_x = normal.right() + 22.0;
    let stroke = Stroke::new(1.2, p.text_muted.gamma_multiply(0.8));
    painter.line_segment([normal.right_center(), pos2(trunk_x, normal.center().y)], stroke);
    let first_y = rect.top() + 12.0 + row_h / 2.0;
    painter.line_segment([pos2(trunk_x, first_y), pos2(trunk_x, first_y + row_h * 2.0)], stroke);
    let target_x = rect.left() + 400.0;
    let rows = [
        ("INSERT", Mode::Insert, "i a o I A O", "Esc"),
        ("VISUAL", Mode::Visual, "v V", "Esc"),
        ("COMMAND", Mode::Command, ": / ?", "Enter or Esc"),
    ];
    for (i, (label, mode, go, back)) in rows.into_iter().enumerate() {
        let y = first_y + i as f32 * row_h;
        let r = pill(pos2(target_x, y), label, mode);
        let to = pos2(r.left() - 6.0, y);
        // The keys that go there sit on the branch, which stops around them.
        let keys_w = keys_width(ui, go);
        let kx = (trunk_x + to.x) / 2.0 - keys_w / 2.0;
        painter.line_segment([pos2(trunk_x, y), pos2(kx - 8.0, y)], stroke);
        painter.line_segment([pos2(kx + keys_w + 4.0, y), to], stroke);
        painter.add(egui::Shape::convex_polygon(vec![to, to + vec2(-7.0, -4.0), to + vec2(-7.0, 4.0)], stroke.color, Stroke::NONE));
        keycaps(painter, kx, y, go);
        // And the way back.
        let bx = r.right() + 14.0;
        let after = keycaps(painter, bx, y, back);
        painter.text(pos2(after + 2.0, y), Align2::LEFT_CENTER, "back to Normal", FontId::proportional(12.0), p.text_muted);
    }
}

/// "d 3 w = delete 3 words": how Vim commands are built.
fn grammar_card(ui: &mut Ui, width: f32) {
    let p = theme::p();
    let (rect, _) = ui.allocate_exact_size(vec2(width.min(720.0), 116.0), Sense::hover());
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(8), p.list_hover.gamma_multiply(0.4), Stroke::new(1.0, p.border), egui::StrokeKind::Inside);
    painter.text(rect.left_top() + vec2(16.0, 18.0), Align2::LEFT_CENTER, "Commands are built like sentences", FontId::proportional(13.5), p.text_bright);
    let y = rect.top() + 54.0;
    let mut x = rect.left() + 16.0;
    let parts = [("d", "verb", "delete"), ("3", "count", "three"), ("w", "motion", "words")];
    for (i, (key, role, word)) in parts.iter().enumerate() {
        if i > 0 {
            let r = painter.text(pos2(x, y), Align2::LEFT_CENTER, "+", FontId::proportional(14.0), p.text_muted);
            x = r.right() + 10.0;
        }
        let right = keycaps(painter, x, y, key);
        painter.text(pos2((x + right) / 2.0 - 1.5, y + 22.0), Align2::CENTER_CENTER, *role, FontId::proportional(10.5), p.text_muted);
        let r = painter.text(pos2(right + 4.0, y), Align2::LEFT_CENTER, *word, FontId::proportional(13.0), p.text_ui);
        x = r.right() + 12.0;
    }
    painter.text(pos2(x + 4.0, y), Align2::LEFT_CENTER, "→  deletes three words", FontId::proportional(13.0), p.text_bright);
    painter.text(
        pos2(rect.left() + 16.0, rect.bottom() - 16.0),
        Align2::LEFT_CENTER,
        "Swap the verb (c changes, y copies) or the motion (e, $, i\") to do other things.",
        FontId::proportional(12.0),
        p.text_muted,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_finds_entries_and_recipes() {
        assert!(any_match("delete"));
        assert!(any_match("quotes"));
        assert!(any_match("ctrl+backspace"));
        assert!(!any_match("zzqx nothing"));
    }
}
