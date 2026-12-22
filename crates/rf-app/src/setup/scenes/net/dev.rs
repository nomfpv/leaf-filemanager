//! Developer tools: the terminal and editor buttons, the agent layer and checkpoints.

use std::path::Path;

use rf_core::terminal::Terminal;

use super::*;
use crate::settings::IdePref;
use crate::t;

fn repo() -> &'static str {
    if cfg!(windows) { "C:\\Users\\user\\projects\\demo" } else { "/home/user/projects/demo" }
}

/// The prompt a terminal greets with in the folder.
fn prompt(term: Terminal) -> String {
    match term {
        Terminal::Cmd => format!("{}>", repo()),
        Terminal::Wsl => "user@pc:/mnt/c/Users/user/projects/demo$".to_string(),
        Terminal::GitBash => "user@pc MINGW64 ~/projects/demo (main) $".to_string(),
        _ if cfg!(windows) => format!("PS {}>", repo()),
        _ => "user@pc:~/projects/demo$".to_string(),
    }
}

pub(super) fn terminal(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let t = clock(v, 6., 0.9, window, cx);
    let custom = s.terminal_custom.trim();
    let own = s.terminal == Terminal::Custom && !custom.is_empty();
    // "Automatic", and a custom command that is not set, open the system's usual terminal
    let automatic = if cfg!(windows) { Terminal::WindowsTerminal } else { Terminal::Konsole };
    let opens = match s.terminal {
        Terminal::Auto => automatic,
        Terminal::Custom if !own => automatic,
        x => x,
    };
    let title = if own { custom.split_whitespace().next().unwrap_or_default().to_string() } else { crate::i18n::t(opens.label()).to_string() };

    let tool = |keys: &[&str], mark: L, on: bool| part(v, keys).flex_shrink_0().child(div().size(px(22.)).flex().items_center().justify_center().rounded(px(p.control_radius)).bg(p.hover).child(icon(mark, 13., if on { p.accent } else { p.text_tertiary })));
    let folder = panel(p)
        .w_full()
        .flex_shrink_0()
        .p_1()
        .flex()
        .flex_col()
        // the tab, with its terminal button
        .child(
            h_flex().child(
                h_flex()
                    .h(px(24.))
                    .w(px(140.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(p.control_radius))
                    .bg(p.tab_active)
                    .child(line("demo").flex_1())
                    .child(part(v, &["tab_terminal_button"]).flex_shrink_0().when(s.tab_terminal_button, |d| d.child(icon(L::SquareTerminal, 11., p.text_secondary)))),
            ),
        )
        .child(
            h_flex()
                .gap_1()
                .items_center()
                .child(h_flex().flex_1().min_w_0().h(px(26.)).px_2().items_center().rounded(px(p.control_radius)).bg(p.field_bg).border_1().border_color(p.field_border).child(line(repo())))
                .child(tool(&["terminal", "terminal_custom"], L::SquareTerminal, true)),
        )
        .child(row(p, L::Folder, p.kinds[0], "src", ""))
        .child(row(p, L::FileText, p.text_secondary, "notes.md", size(v, 12_000)))
        .child(
            h_flex()
                .h(px(26.))
                .gap_2()
                .px_1()
                .items_center()
                .text_color(p.status_text_secondary)
                .child(line(t!("2 items · Git repository: main")).flex_1())
                .child(part(v, &["ide_button", "ide_path"]).flex_shrink_0().child(if s.ide_button == IdePref::Never {
                    dim(p, t!("No editor button")).text_color(p.text_tertiary)
                } else {
                    h_flex().gap_1().items_center().child(icon(L::Code, 12., p.accent)).child(line(t!("Open in editor")))
                })),
        );

    let command = custom.replace("{path}", repo());
    let typed = "git status";
    let shown = &typed[..((t * 2.) * typed.len() as f32).min(typed.len() as f32) as usize];
    let screen = part(v, &["terminal", "terminal_custom"]).flex_1().min_h_0().overflow_hidden().child(
        v_flex()
            .size_full()
            .overflow_hidden()
            .rounded(px(p.radius))
            .bg(rgb(0x101214))
            .text_color(rgb(0xD6DAE0))
            .child(h_flex().w_full().h(px(22.)).flex_shrink_0().gap_2().px_2().items_center().bg(rgb(0x1C1F23)).child(icon(L::SquareTerminal, 12., p.accent)).child(line(title)))
            .child(
                v_flex()
                    .p_2()
                    .gap_1()
                    .font_family(p.font_mono)
                    .when(own, |d| d.child(div().text_color(rgb(0x8B929C)).child(command)))
                    .when(s.terminal == Terminal::Custom && !own, |d| d.child(div().text_color(rgb(0x8B929C)).child(t!("Not set: Automatic is used"))))
                    .child(div().child(format!("{} {shown}_", prompt(opens)))),
            ),
    );
    ground(v).child(folder).child(screen).into_any_element()
}

pub(super) fn agents(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let t = clock(v, 4., 0.5, window, cx);
    let on = s.ai_layer;
    // a session's mark breathes while it works
    let dot = |d: Div| d.child(div().size(px(7.)).flex_shrink_0().rounded_full().bg(p.accent.opacity(0.55 + 0.45 * (t * std::f32::consts::TAU).cos().abs())));

    let file = |mark: L, color: Hsla, name: &str, working: bool| {
        let r = h_flex().h(px(21.)).flex_shrink_0().px_1().gap_2().items_center().child(icon(mark, 14., color)).child(line(name.to_string()));
        if working { dot(r) } else { r }
    };
    let ghost = (on && s.ghost_files).then(|| {
        h_flex()
            .h(px(21.))
            .flex_shrink_0()
            .px_1()
            .gap_2()
            .items_center()
            .border_t_1()
            .border_color(p.divider)
            .child(line("old-search.rs").flex_1().opacity(0.5).line_through().text_color(p.text_secondary))
            .child(div().text_color(p.accent).child(t!("Restore")))
            .child(div().text_color(p.text_tertiary).child(t!("Dismiss")))
    });
    let budget = u64::from(s.agent_budget_k) * 1000;
    // the made-up day used 1.4 million new tokens
    let filled = if budget == 0 { 0 } else { ((1_400_000. / budget as f64) * 12.).round().clamp(0., 12.) as usize };
    let ring = (on && budget > 0).then(|| {
        div().relative().size(px(16.)).flex_shrink_0().children((0..12).map(|i| {
            let a = i as f32 * std::f32::consts::TAU / 12.;
            let (x, y) = (8. + 6. * a.sin() - 1.25, 8. - 6. * a.cos() - 1.25);
            div().absolute().left(px(x)).top(px(y)).size(px(2.5)).rounded_full().bg(if i < filled { p.accent } else { p.border_strong })
        }))
    });
    let folder = part(v, &["ai_layer"]).flex_1().min_h_0().overflow_hidden().child(
        panel(p)
            .size_full()
            .p_1()
            .flex()
            .flex_col()
            .child(file(L::Folder, p.kinds[0], "demo", on))
            .child(file(L::FileText, p.text_secondary, "search.rs", false))
            .child(file(L::FileText, p.text_secondary, "notes.md", false))
            .children(ghost.map(|g| part(v, &["ghost_files"]).flex_shrink_0().child(g)))
            .child(div().flex_1())
            .child(
                h_flex()
                    .h(px(20.))
                    .flex_shrink_0()
                    .px_1()
                    .gap_2()
                    .items_center()
                    .text_color(p.status_text_secondary)
                    .child(line(if on { t!("1 agent session working") } else { t!("Agent layer off") }).flex_1())
                    .child(part(v, &["agent_budget_k"]).flex_shrink_0().child(h_flex().gap_1().items_center().when(budget == 0, |d| d.child(dim(p, t!("No ring")))).children(ring))),
            ),
    );

    let ops = part(v, &["agent_file_ops"]).flex_shrink_0().child(if s.agent_file_ops {
        v_flex()
            .w_full()
            .p_2()
            .gap_1()
            .rounded(theme::RADIUS)
            .bg(p.card_bg)
            .border_1()
            .border_color(p.border)
            .shadow_lg()
            .child(line(t!("An agent wants to move 3 items in demo")).font_weight(FontWeight::SEMIBOLD))
            .child(h_flex().gap_2().justify_end().child(chip(p, t!("Deny"), false)).child(chip(p, t!("Allow for this session"), true)))
    } else {
        h_flex().w_full().px_1().gap_2().items_center().child(icon(L::Lock, 13., p.text_tertiary)).child(dim(p, t!("Agents cannot move or delete files through leaf")))
    });

    // the folder of a new lane, from the pattern
    let lane = crate::lanes::folder_for(&s.lane_folder, Path::new(repo()), "fix-search").display().to_string();
    let lanes = part(v, &["lane_folder"]).flex_shrink_0().child(h_flex().w_full().px_1().gap_2().items_center().child(icon(L::GitBranchPlus, 13., p.text_secondary)).child(dim(p, format!("{} {lane}", t!("New lane:")))));

    ground(v).child(folder).child(ops).child(lanes).into_any_element()
}

pub(super) fn checkpoints(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let s = v.s;
    let t = clock(v, 3., 0.5, window, cx);
    let keep = s.checkpoint_keep.clamp(1, 100);
    let taking = t > 0.55;

    // one point per checkpoint kept; a new one pushes the oldest out
    let point = |color: Hsla| div().size(px(if keep > 50 { 9. } else { 13. })).flex_shrink_0().rounded(px(3.)).bg(color);
    let row_of = part(v, &["checkpoint_keep"]).flex_shrink_0().child(
        panel(p)
            .w_full()
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .child(dim(p, t!("{n} checkpoints kept, oldest first").replace("{n}", &keep.to_string())))
            .child(h_flex().w_full().flex_wrap().gap(px(3.)).children((0..keep).map(|i| {
                point(if i == 0 && taking { p.warning.opacity(1. - (t - 0.55) / 0.45) } else if i + 1 == keep { p.accent } else { p.accent.opacity(0.45) })
            })).when(taking, |d| d.child(point(p.accent.opacity((t - 0.55) / 0.45))))),
    );

    // a folder outside git is copied, if it fits
    let folder = 1400u64;
    let cap = u64::from(s.checkpoint_cap_mb);
    let fits = folder <= cap;
    let limit = part(v, &["checkpoint_cap_mb"]).flex_shrink_0().px_1().child(
        v_flex()
            .gap_1()
            .child(h_flex().gap_2().child(line(format!("holiday-photos ({})", size(v, folder * 1_048_576))).flex_1()).child(dim(p, if fits { t!("Fits").to_string() } else { t!("Too big: refused").to_string() }).text_color(if fits { p.success } else { p.warning })))
            .child(bar(p, folder as f32 / cap.max(1) as f32, if fits { p.accent } else { p.warning })),
    );

    // copy as context: what goes in
    let files: [(&str, u64); 6] = [("search.rs", 40), ("notes.md", 12), ("schema.sql", 180), ("report.csv", 420), ("build.log", 700), ("export.json", 3000)];
    let (each, most) = (u64::from(s.context_max_file_kb), u64::from(s.context_max_total_kb));
    let mut total = 0;
    let mut stopped = false;
    let rows: Vec<Div> = files
        .iter()
        .map(|(name, kb)| {
            let big = *kb > each;
            if !big {
                stopped |= total + kb > most;
                total += if stopped { 0 } else { *kb };
            }
            let out = big || stopped;
            let note = if big { t!("left out") } else if stopped { t!("stops here") } else { "" };
            h_flex()
                .h(px(18.))
                .flex_shrink_0()
                .gap_2()
                .px_1()
                .items_center()
                .child(icon(if out { L::X } else { L::Check }, 12., if out { p.text_tertiary } else { p.accent }))
                .child(line(*name).flex_1().when(out, |d| d.text_color(p.text_tertiary)))
                .child(dim(p, note))
                .child(div().w(px(56.)).flex_shrink_0().text_right().text_color(p.text_tertiary).child(size(v, kb * 1024)))
        })
        .collect();
    let context = part(v, &["context_max_file_kb", "context_max_total_kb"]).flex_1().min_h_0().overflow_hidden().child(
        panel(p)
            .size_full()
            .p_1()
            .flex()
            .flex_col()
            .child(dim(p, format!("{}: {} / {}", t!("Copy as context"), size(v, total * 1024), size(v, most * 1024))).px_1().flex_shrink_0())
            .children(rows),
    );

    ground(v).child(row_of).child(limit).child(context).into_any_element()
}
