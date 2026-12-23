//! Says once per start which of the user's lists (servers, tags, download queues) could not be read. Nothing of them is lost
//! (`rf_core::kept`), but an empty list without a word looks like it.

use gpui_kit::App;
use rf_core::kept::Problem;

use crate::t;

/// Called once the lists have been read.
pub fn tell(cx: &mut App) {
    crate::hosts_ui::ensure(cx);
    for p in rf_core::kept::problems() {
        let msg = text(&p);
        crate::status_center::start(cx, title(&p).to_string(), move |_| anyhow::bail!("{msg}"));
    }
}

fn title(p: &Problem) -> &'static str {
    match p.path.file_name().and_then(|n| n.to_str()) {
        Some(rf_core::hosts::FILE_NAME) => t!("Saved servers"),
        Some("tags.json") => t!("Tags"),
        Some("downloads.json") => t!("Download list"),
        Some("usenet.json") => t!("Usenet queue"),
        Some("torrents.json") => t!("Torrents"),
        _ => t!("Saved list"),
    }
}

fn text(p: &Problem) -> String {
    match &p.moved_to {
        Some(to) => format!("{} {} ({})", t!("The file is damaged, so the list starts empty. It was not deleted but moved to:"), to.display(), p.reason),
        None => format!(
            "{} {} ({}). {}",
            t!("This list could not be read:"),
            p.path.display(),
            p.reason,
            t!("Nothing is lost: leaf does not write over it. Restart leaf to get it back; what you add until then is kept too.")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_list_has_its_name_and_the_place_is_said() {
        let at = |n: &str, moved: Option<&str>| Problem { path: std::path::Path::new("cfg").join(n), reason: "locked".into(), moved_to: moved.map(Into::into) };
        for n in [rf_core::hosts::FILE_NAME, "tags.json", "downloads.json", "usenet.json", "torrents.json"] {
            assert_ne!(title(&at(n, None)), "Saved list", "{n}");
        }
        assert!(text(&at("tags.json", None)).contains("tags.json (locked)"));
        assert!(text(&at("tags.json", Some("tags.json.corrupt-1"))).contains("tags.json.corrupt-1 (locked)"));
    }
}
