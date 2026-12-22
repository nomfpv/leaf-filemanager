//! A running copy: where its progress is shown, how the files go (several at once or one by one), the check afterwards, the speed
//! limit and the download mark in WSL.

use super::*;
use crate::settings::{CopyVerify, TransferProgress};
use crate::t;

const FILES: [(&str, u64); 6] = [
    ("holiday-photos.zip", 1_400_000_000),
    ("trail.jpg", 6_300_000),
    ("budget-2026.xlsx", 84_000),
    ("notes.md", 12_000),
    ("trail-ride.mp4", 870_000_000),
    ("map.pdf", 3_100_000),
];

/// The speed of the made-up copy without a limit, in MB/s.
const FREE_SPEED: f32 = 300.;

pub(super) fn transfer(v: View<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = v.p;
    let t = clock(v, 8., 0.45, window, cx);
    // the loop: copy, then check, then done for a moment
    let check = match v.s.copy_verify {
        CopyVerify::Off => 0.,
        CopyVerify::Quick => 0.08,
        CopyVerify::Full => 0.3,
    };
    let copy_end = 0.86 - check;
    let copy = (t / copy_end).min(1.);
    let verifying = check > 0. && t > copy_end && t < 0.86;
    let done = t >= 0.86;
    let limit = v.s.copy_speed_limit;
    let top = if limit == 0 { FREE_SPEED } else { (limit as f32).min(FREE_SPEED) };
    let speed = top * (0.9 + 0.1 * (t * 60.).sin());
    let speed_text = format!("{}/{}", size(v, (speed * 1_048_576.) as u64), t!("s"));
    let frac = if verifying { (t - copy_end) / check } else { copy };
    let words: &str = if done { t!("Completed") } else if verifying { t!("Verifying") } else { t!("Copying 6 items") };
    let pct = format!("{:.0} %", frac * 100.);
    let mode = v.s.transfer_progress;
    let strip_on = mode == TransferProgress::StatusBar && v.s.show_statusbar;
    let card_on = mode == TransferProgress::FloatingCard || (mode == TransferProgress::StatusBar && !v.s.show_statusbar);

    // the title line with the Status Center's button (its ring turns in every mode)
    let header = h_flex()
        .w_full()
        .flex_shrink_0()
        .gap_2()
        .items_center()
        .child(icon(L::Folder, 14., p.kinds[0]))
        .child(line("backup").flex_1())
        .when(mode == TransferProgress::StatusCenter, |d| d.child(dim(p, t!("Progress is in the Status Center")).flex_shrink(1.)))
        .child(
            part(v, if mode == TransferProgress::StatusCenter { &["transfer_progress"] } else { &[] }).child(
                div().size(px(22.)).flex().items_center().justify_center().rounded_full().border_2().border_color(if done { p.border } else { p.accent }).child(icon(L::Download, 11., p.text_secondary)),
            ),
        );

    // the check after copying
    let step = |label: &str, state: u8| {
        h_flex()
            .gap_1()
            .items_center()
            .flex_shrink_0()
            .child(icon(if state == 2 { L::Check } else { L::Circle }, 10., if state == 0 { p.text_tertiary } else { p.accent }))
            .child(div().whitespace_nowrap().text_color(if state == 1 { p.text } else { p.text_secondary }).child(label.to_string()))
    };
    let check_label = match v.s.copy_verify {
        CopyVerify::Off => None,
        CopyVerify::Quick => Some(t!("Verify: size and date")),
        CopyVerify::Full => Some(t!("Verify: content")),
    };
    let phases = part(v, &["copy_verify"]).flex_shrink_0().px_1().child(
        h_flex()
            .gap_3()
            .items_center()
            .overflow_hidden()
            .child(step(t!("Copy"), if copy < 1. { 1 } else { 2 }))
            .children(check_label.map(|l| step(l, if done { 2 } else if verifying { 1 } else { 0 })))
            .child(step(t!("Done"), if done { 2 } else { 0 })),
    );

    // the speed over time, under the limit
    let ceiling = top / FREE_SPEED;
    let curve = part(v, &["copy_speed_limit"]).flex_shrink_0().px_1().child(
        h_flex()
            .gap_2()
            .items_end()
            .child(h_flex().flex_1().min_w_0().h(px(28.)).gap(px(2.)).items_end().overflow_hidden().children((0..40).map(|i| {
                let wave = 0.82 + 0.18 * ((i as f32 * 0.9).sin() * (i as f32 * 0.37).cos()).abs();
                let h = 28. * ceiling * if limit == 0 { wave } else { 0.96 + 0.04 * wave };
                let past = (i as f32) / 40. <= copy;
                div().flex_1().h(px(h.max(2.))).rounded(px(1.)).bg(if past { p.accent.opacity(0.75) } else { p.pressed })
            })))
            .child(
                v_flex()
                    .w(px(96.))
                    .flex_shrink_0()
                    .items_end()
                    .child(line(speed_text.clone()))
                    .child(dim(p, if limit == 0 { t!("No limit").to_string() } else { t!("Limit {n} MB/s").replace("{n}", &limit.to_string()) })),
            ),
    );

    // the files: several at once, or one after the other
    let fast = v.s.fast_file_ops;
    let n = FILES.len() as f32;
    let files = part(v, &["fast_file_ops"]).flex_1().min_h_0().overflow_hidden().child(panel(p).size_full().p_1().flex().flex_col().children(FILES.iter().enumerate().map(|(i, (name, bytes))| {
        let own = if fast {
            // small files are through at once, the big ones run beside them
            let rate = if *bytes > 500_000_000 { 1. } else if i < 4 { 3. } else { 2. };
            (copy * rate - if i >= 4 { 0.4 } else { 0. }).clamp(0., 1.)
        } else {
            (copy * n - i as f32).clamp(0., 1.)
        };
        h_flex()
            .w_full()
            .h(px(18.))
            .flex_shrink_0()
            .gap_2()
            .px_1()
            .items_center()
            .child(icon(if own >= 1. { L::Check } else { L::File }, 12., if own > 0. { p.accent } else { p.text_tertiary }))
            .child(line(*name).flex_1())
            .child(div().w(px(70.)).flex_shrink_0().when(own > 0. && own < 1., |d| d.child(bar(p, own, p.accent))))
            .child(div().w(px(56.)).flex_shrink_0().text_right().text_color(p.text_tertiary).child(size(v, *bytes)))
    })));

    // copying into WSL: the mark file beside a file from the internet
    let marked = !v.s.wsl_drop_zone;
    let wsl = part(v, &["wsl_drop_zone"]).flex_1().min_w_0().px_1().child(
        v_flex()
            .overflow_hidden()
            .child(dim(p, t!("Copied into WSL")))
            .child(line("trail.jpg"))
            .child(line("trail.jpg:Zone.Identifier").when(!marked, |d| d.line_through().text_color(p.text_disabled))),
    );

    let card = card_on.then(|| {
        part(v, &["transfer_progress"]).w(px(240.)).flex_shrink_0().child(
            v_flex()
                .w_full()
                .p_2()
                .gap_1()
                .rounded(theme::RADIUS)
                .bg(p.card_bg)
                .border_1()
                .border_color(p.border)
                .shadow_lg()
                .child(h_flex().gap_2().items_center().child(icon(if done { L::CircleCheck } else { L::LoaderCircle }, 14., p.accent)).child(line(words).flex_1().font_weight(FontWeight::SEMIBOLD)).child(icon(L::ChevronDown, 12., p.text_secondary)))
                .child(h_flex().gap_2().items_center().child(div().flex_1().child(bar(p, frac, p.accent))).child(div().w(px(36.)).flex_shrink_0().text_right().child(pct.clone())))
                .child(h_flex().gap_2().child(dim(p, size(v, 2_280_000_000)).flex_1()).child(dim(p, speed_text.clone()).flex_shrink_0())),
        )
    });

    let status = h_flex()
        .w_full()
        .h(px(28.))
        .flex_shrink_0()
        .gap_3()
        .items_center()
        .px_1()
        .rounded(px(p.control_radius))
        .bg(p.status_bg)
        .text_color(p.status_text_secondary)
        .child(div().flex_shrink_0().child(t!("6 items")))
        .when(strip_on, |d| {
            d.child(
                part(v, &["transfer_progress"]).flex_1().min_w_0().child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .overflow_hidden()
                        .child(icon(L::Copy, 14., p.text_tertiary))
                        .child(line(words).flex_shrink(1.))
                        .child(div().w(px(90.)).flex_shrink_0().child(bar(p, frac, p.accent)))
                        .child(div().flex_shrink_0().child(pct.clone()))
                        .when(!done && !verifying, |d| d.child(line(speed_text.clone()))),
                ),
            )
        });

    ground(v)
        .child(header)
        .child(phases)
        .child(curve)
        .child(files)
        .child(h_flex().w_full().flex_shrink_0().gap_2().items_end().child(wsl).children(card))
        .child(status)
        .into_any_element()
}
