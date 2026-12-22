//! Native font bootstrap for plot rendering.
//!
//! ggsql shapes plot text (axis titles, ticks, legends) with parley/fontique.
//! On a normal desktop OS the font context enumerates system fonts; in some
//! native environments it enumerates none (minimal containers, chroots,
//! Android/Alpine setups where fontconfig discovery is unavailable). ggsql
//! then draws the plot chrome but silently drops every text run, so axes and
//! legends look empty.
//!
//! [`ensure_render_fonts`] detects that case once per process, registers a
//! bundled/system font file with `ggsql::fonts::register_font`, and maps the
//! CSS generic families to the registered family. Set `Q2DASH_FONT` to force a
//! specific TTF/OTF file.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const PREFERRED_FONT_FILES: &[&str] = &[
    "dejavusans.ttf",
    "droidsans.ttf",
    "liberationsans-regular.ttf",
    "notosans-regular.ttf",
    "arial.ttf",
    "helvetica.ttf",
    "ubuntu-r.ttf",
    "cantarell-regular.otf",
    "dejavusans-bold.ttf",
    "droidsans-bold.ttf",
];

fn font_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("Q2DASH_FONT_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    for path in [
        "/usr/share/fonts",
        "/usr/local/share/fonts",
        "/library/fonts",
        "/system/library/fonts",
        "/Library/Fonts",
        "/System/Library/Fonts",
    ] {
        dirs.push(PathBuf::from(path));
    }
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(Path::new(&home).join(".fonts"));
        dirs.push(Path::new(&home).join(".local/share/fonts"));
    }
    if let Ok(windir) = std::env::var("WINDIR") {
        dirs.push(Path::new(&windir).join("Fonts"));
    }
    dirs
}

fn collect_font_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 || out.len() >= 4096 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_font_files(&path, depth + 1, out);
        } else if file_type.is_file() {
            let extension = path
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| extension.to_ascii_lowercase());
            if matches!(extension.as_deref(), Some("ttf" | "otf")) {
                out.push(path);
            }
        }
    }
}

fn font_score(path: &Path) -> usize {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    PREFERRED_FONT_FILES
        .iter()
        .position(|preferred| name == *preferred)
        .unwrap_or(PREFERRED_FONT_FILES.len())
}

fn register_first_usable(candidates: &[PathBuf]) -> Option<Vec<String>> {
    for path in candidates {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        // Skip absurdly large files; plot labels only need a regular face.
        if bytes.len() > 32 * 1024 * 1024 {
            continue;
        }
        if let Ok(families) = ggsql::fonts::register_font(bytes)
            && !families.is_empty()
        {
            return Some(families);
        }
    }
    None
}

/// Make sure at least one font family is available for ggsql text shaping and
/// that CSS generic families resolve to it. Idempotent and cheap after the
/// first call.
pub fn ensure_render_fonts() -> bool {
    static INIT: OnceLock<bool> = OnceLock::new();
    *INIT.get_or_init(|| {
        if !ggsql::fonts::registered_font_families().is_empty() {
            return true;
        }
        let mut candidates = Vec::new();
        if let Ok(forced) = std::env::var("Q2DASH_FONT") {
            candidates.push(PathBuf::from(forced));
        }
        let mut discovered = Vec::new();
        for dir in font_dirs() {
            collect_font_files(&dir, 0, &mut discovered);
        }
        discovered.sort_by(|left, right| {
            font_score(left)
                .cmp(&font_score(right))
                .then_with(|| left.as_os_str().cmp(right.as_os_str()))
        });
        discovered.dedup();
        candidates.extend(discovered);
        let Some(families) = register_first_usable(&candidates) else {
            eprintln!(
                "q2dash: no fonts registered for plot text (set Q2DASH_FONT to a .ttf/.otf file \
                 or install fonts such as DejaVu Sans); axis/legend labels will be empty"
            );
            return false;
        };
        for kind in ["sans-serif", "serif", "monospace", "system-ui"] {
            let _ = ggsql::fonts::set_generic_family(kind, &families);
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_fonts_sort_before_others() {
        let dejavu = Path::new("/usr/share/fonts/dejavu/DejaVuSans.ttf");
        let other = Path::new("/usr/share/fonts/android/NotoSerifMalayalam-VF.ttf");
        assert!(font_score(dejavu) < font_score(other));
    }

    #[test]
    fn ensure_render_fonts_is_idempotent() {
        let _ = ensure_render_fonts();
        let _ = ensure_render_fonts();
    }
}
