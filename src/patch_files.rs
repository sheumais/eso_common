//! Copies the raw files that change with every patch into one folder, each with a dump next to it, so two patches
//! can be compared with a plain diff.
//!
//! | source                                   | written                                   |
//! |------------------------------------------|-------------------------------------------|
//! | `<game>/depot/eso.mnf`                   | `eso.mnf`, `eso_mnf.csv`                   |
//! | `<game>/vo_en/esoaudioen.mnf`            | `esoaudioen.mnf`, `esoaudioen_mnf.csv`     |
//! | `<game>/vo_soundsets/esoaudiosoundsets.mnf` | `esoaudiosoundsets.mnf`, `esoaudiosoundsets_mnf.csv` |
//! | `en.lang` (read out of eso.mnf)          | `en.lang`, `en_lang.csv`                   |
//!
//! `<name>_mnf.csv` is the same file-table dump `MnfFile::dump_file_table` / `--mnf-output-file-table` writes.
//! `<game>` is the parent of the folder that holds the main MNF; both audio paths can be given explicitly.

use crate::error::{EsoError, Result};
use crate::lang::EsoLangFile;
use crate::mnf::MnfFile;
use crate::util::ensure_path_exists;
use crate::{eso_error, print_error};
use std::path::{Path, PathBuf};

/// Relative to the game folder.
pub const VO_EN_REL: &str = "vo_en/esoaudioen.mnf";
pub const VO_SOUNDSETS_REL: &str = "vo_soundsets/esoaudiosoundsets.mnf";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchExtractKind {
    /// `vo_en/esoaudioen.mnf` only.
    VoEn,
    /// `vo_soundsets/esoaudiosoundsets.mnf` only.
    VoSoundsets,
    /// eso.mnf, both audio MNFs and en.lang.
    All,
}

#[derive(Debug, Clone, Default)]
pub struct PatchExtractOptions {
    /// The main `eso.mnf` (`--mnf`). Needed for `All`, and to work out the game folder.
    pub mnf_filename: String,
    /// Overrides for the audio MNFs; empty = `<game>/vo_en/...` and `<game>/vo_soundsets/...`.
    pub vo_en_filename: String,
    pub vo_soundsets_filename: String,
    /// Output folder; empty = `./export/mnf` (single file) or `./export/patch_check` (`All`).
    pub output_path: String,
    /// Oodle library (file or folder), used to read en.lang out of the main MNF. Empty = default search.
    pub oodle_path: String,
    /// Only say what would be written.
    pub dry_run: bool,
}

/// The game folder: `<game>/depot/eso.mnf` -> `<game>`.
pub fn game_dir(main_mnf: &str) -> PathBuf {
    Path::new(main_mnf)
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

pub fn vo_en_path(opts: &PatchExtractOptions) -> PathBuf {
    if !opts.vo_en_filename.is_empty() {
        PathBuf::from(&opts.vo_en_filename)
    } else {
        game_dir(&opts.mnf_filename).join(VO_EN_REL)
    }
}

pub fn vo_soundsets_path(opts: &PatchExtractOptions) -> PathBuf {
    if !opts.vo_soundsets_filename.is_empty() {
        PathBuf::from(&opts.vo_soundsets_filename)
    } else {
        game_dir(&opts.mnf_filename).join(VO_SOUNDSETS_REL)
    }
}

fn output_dir(kind: PatchExtractKind, opts: &PatchExtractOptions) -> String {
    if !opts.output_path.is_empty() {
        opts.output_path.clone()
    } else if kind == PatchExtractKind::All {
        "./export/patch_check".to_string()
    } else {
        "./export/mnf".to_string()
    }
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Copies `src` into `dest_dir` and writes `<stem>_mnf.csv` beside the copy.
pub fn extract_mnf(label: &str, src: &Path, dest_dir: &str, dry_run: bool) -> Result<()> {
    if !src.is_file() {
        return Err(eso_error!("{}: '{}' does not exist (give its path explicitly if the game is installed elsewhere).", label, src.display()));
    }
    let name = src.file_name().ok_or_else(|| EsoError::new(format!("{}: '{}' has no file name", label, src.display())))?;
    let stem = src.file_stem().unwrap_or(name).to_string_lossy().into_owned();
    let dest = Path::new(dest_dir).join(name);
    let csv = Path::new(dest_dir).join(format!("{}_mnf.csv", stem));

    if dry_run {
        print_error!("{}: would copy {} -> {} and write {}", label, src.display(), dest.display(), csv.display());
        return Ok(());
    }
    if !ensure_path_exists(dest_dir) {
        return Err(eso_error!("{}: could not create '{}'", label, dest_dir));
    }
    let bytes = std::fs::copy(src, &dest).map_err(|e| eso_error!("{}: cannot copy '{}': {}", label, src.display(), e))?;

    // Entry names come from the ZOSFT when the MNF has one; the audio MNFs may not, so that is optional.
    let mut mnf = MnfFile::new();
    mnf.load(&path_str(src)).map_err(|e| eso_error!("{}: failed to load '{}': {}", label, src.display(), e))?;
    let _ = mnf.load_zosft();
    mnf.dump_file_table(&path_str(&csv))?;
    print_error!("{}: copied {} bytes -> {}; {} entries -> {}", label, bytes, dest.display(), mnf.file_table().len(), csv.display());
    Ok(())
}

/// Writes `en.lang` (as stored in the archive) and `en_lang.csv` for an MNF that has been loaded together with its ZOSFT.
pub fn extract_lang(mnf: &MnfFile, dest_dir: &str, dry_run: bool) -> Result<()> {
    let is_en = |n: &str| n.rsplit(|c| c == '/' || c == '\\').next() == Some("en.lang");
    let hits: Vec<_> = mnf.file_table().iter().filter(|e| mnf.zosft_name(e).map(is_en).unwrap_or(false)).collect();
    let Some(entry) = hits.last() else {
        return Err(eso_error!("en.lang was not found in the MNF (no ZOSFT name matches)."));
    };
    if hits.len() > 1 {
        print_error!("Warning: {} entries are named en.lang; using the last (index {}).", hits.len(), entry.index);
    }

    let dest = Path::new(dest_dir).join("en.lang");
    let csv = Path::new(dest_dir).join("en_lang.csv");
    if dry_run {
        print_error!("en.lang: would write entry {} -> {} and {}", entry.index, dest.display(), csv.display());
        return Ok(());
    }
    if !ensure_path_exists(dest_dir) {
        return Err(eso_error!("en.lang: could not create '{}'", dest_dir));
    }
    let bytes = mnf.read_entry(entry, None)?;
    std::fs::write(&dest, &bytes).map_err(|e| eso_error!("en.lang: cannot write '{}': {}", dest.display(), e))?;

    let mut lang = EsoLangFile::new();
    lang.parse_data(&bytes)?;
    lang.dump_csv(&path_str(&csv), false)?;
    print_error!("en.lang: entry {} ({} bytes) -> {}; {} records -> {}", entry.index, bytes.len(), dest.display(), lang.num_records(), csv.display());
    Ok(())
}

/// Runs the extraction for `kind`. Every part is attempted; the error returned (if any) lists the ones that failed.
pub fn extract(kind: PatchExtractKind, opts: &PatchExtractOptions) -> Result<()> {
    let dest = output_dir(kind, opts);
    let mut failures: Vec<String> = Vec::new();
    let mut note = |r: Result<()>| {
        if let Err(e) = r {
            failures.push(e.to_string());
        }
    };

    if kind == PatchExtractKind::All {
        if opts.mnf_filename.is_empty() {
            return Err(eso_error!("The main MNF path is needed to extract the patch files."));
        }
        note(extract_mnf("eso.mnf", Path::new(&opts.mnf_filename), &dest, opts.dry_run));
    }
    if kind != PatchExtractKind::VoSoundsets {
        note(extract_mnf("esoaudioen.mnf", &vo_en_path(opts), &dest, opts.dry_run));
    }
    if kind != PatchExtractKind::VoEn {
        note(extract_mnf("esoaudiosoundsets.mnf", &vo_soundsets_path(opts), &dest, opts.dry_run));
    }

    if kind == PatchExtractKind::All {
        #[cfg(feature = "native")]
        {
            let p = if opts.oodle_path.is_empty() { None } else { Some(opts.oodle_path.as_str()) };
            let _ = crate::oodle::try_load_oodle_lib_from(p);
        }
        let mut main = MnfFile::new();
        match main.load(&opts.mnf_filename) {
            Ok(()) => {
                let _ = main.load_zosft();
                note(extract_lang(&main, &dest, opts.dry_run));
            }
            Err(e) => note(Err(eso_error!("Failed to load '{}': {}", opts.mnf_filename, e))),
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(EsoError::new(format!("{} part(s) failed:\n  {}", failures.len(), failures.join("\n  "))))
    }
}
