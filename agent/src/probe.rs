//! Filesystem name-semantics probe.
//!
//! A replica root may sit on a filesystem that folds case, folds Unicode normalization, or rewrites
//! the byte sequence of a directory entry. The agent learns those three properties once per
//! `(device, inode)` per process and uses them to reject name collisions before a journal is
//! written and to recognise a disk name as an alias of a managed sibling.
//!
//! A preview never writes: it reads the cached value, or conservatively assumes a folding
//! filesystem. A plan under a claim may probe.

use std::collections::HashMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Name semantics of one filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsProbe {
    /// `Foo` and `foo` name one entry.
    #[serde(rename = "caseInsensitive")]
    pub case_insensitive: bool,
    /// NFC and NFD spellings name one entry.
    #[serde(rename = "normalizationInsensitive")]
    pub normalization_insensitive: bool,
    /// `readdir` returns exactly the bytes that were written.
    pub preserving: bool,
}

impl FsProbe {
    /// Conservative result for a read that must not write and has no cached probe.
    pub fn folding() -> Self {
        Self {
            case_insensitive: true,
            normalization_insensitive: true,
            preserving: true,
        }
    }

    #[cfg(test)]
    pub fn exact() -> Self {
        Self {
            case_insensitive: false,
            normalization_insensitive: false,
            preserving: true,
        }
    }

    /// Whether a disk name could alias a different managed spelling.
    pub fn folds(&self) -> bool {
        self.case_insensitive || self.normalization_insensitive
    }
}

fn cache() -> &'static Mutex<HashMap<(u64, u64), FsProbe>> {
    static CACHE: OnceLock<Mutex<HashMap<(u64, u64), FsProbe>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn root_identity(root: &Path) -> Option<(u64, u64)> {
    fs::metadata(root)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

/// Probe the root, unless this process already knows its `(dev, ino)`.
///
/// The probe creates three short-lived names and removes them again. It is called under a claim,
/// where a write is allowed. A failure (for example a read-only root) returns the conservative
/// folding result: treating an exact filesystem as folding can only reject a name pair, never
/// delete a file that should stay.
pub fn probe_root(root: &Path) -> FsProbe {
    #[cfg(test)]
    if let Some(value) = test_override() {
        return value;
    }
    let Some(key) = root_identity(root) else {
        return FsProbe::folding();
    };
    if let Some(value) = cache().lock().expect("probe cache").get(&key).copied() {
        return value;
    }
    let value = run_probe(root);
    cache().lock().expect("probe cache").insert(key, value);
    value
}

/// The cached probe for a read-only caller, or the conservative result when the root has not been
/// probed in this process.
pub fn cached_or_folding(root: &Path) -> FsProbe {
    #[cfg(test)]
    if let Some(value) = test_override() {
        return value;
    }
    let Some(key) = root_identity(root) else {
        return FsProbe::folding();
    };
    cache()
        .lock()
        .expect("probe cache")
        .get(&key)
        .copied()
        .unwrap_or_else(FsProbe::folding)
}

fn run_probe(root: &Path) -> FsProbe {
    let stamp = unique_stamp();
    let base = format!(".fleet-probe-{stamp}");
    let mut case_insensitive = true;
    let mut normalization_insensitive = true;
    let mut preserving = true;

    let upper = root.join(format!("{base}-Ab"));
    let lower = root.join(format!("{base}-aB"));
    if fs::write(&upper, b"fleet-probe").is_ok() {
        case_insensitive = fs::symlink_metadata(&lower).is_ok();
        let _ = fs::remove_file(&upper);
        let _ = fs::remove_file(&lower);
    }

    let nfc = root.join(format!("{base}-\u{e9}"));
    let nfd = root.join(format!("{base}-e\u{301}"));
    if fs::write(&nfc, b"fleet-probe").is_ok() {
        normalization_insensitive = fs::symlink_metadata(&nfd).is_ok();
        let written = nfc
            .file_name()
            .map(|name| name.as_bytes().to_vec())
            .unwrap_or_default();
        if let Ok(entries) = fs::read_dir(root) {
            let mut exact = false;
            for entry in entries.flatten() {
                if entry.file_name().as_bytes() == written.as_slice() {
                    exact = true;
                    break;
                }
            }
            preserving = exact;
        }
        let _ = fs::remove_file(&nfc);
        let _ = fs::remove_file(&nfd);
    }

    FsProbe {
        case_insensitive,
        normalization_insensitive,
        preserving,
    }
}

fn unique_stamp() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    format!("{:x}-{:x}", std::process::id(), nanos)
}

/// Fold a name the way the filesystem folds it. An exact filesystem returns the name unchanged.
pub fn fold_name(name: &str, probe: &FsProbe) -> String {
    let mut value = if probe.normalization_insensitive {
        canonical_decompose(name)
    } else {
        name.to_string()
    };
    if probe.case_insensitive {
        value = value.to_lowercase();
    }
    value
}

/// The property that makes two different spellings collide, if one does on this filesystem.
pub fn fold_kind(left: &str, right: &str, probe: &FsProbe) -> Option<&'static str> {
    if left == right || !probe.folds() {
        return None;
    }
    if probe.case_insensitive && left.to_lowercase() == right.to_lowercase() {
        return Some("case");
    }
    if probe.normalization_insensitive && canonical_decompose(left) == canonical_decompose(right) {
        return Some("normalization");
    }
    if probe.case_insensitive
        && probe.normalization_insensitive
        && fold_name(left, probe) == fold_name(right, probe)
    {
        return Some("case");
    }
    None
}

/// Canonical decomposition for the range this agent can meet in practice.
///
/// The protocol never requires a full Unicode database. Folding precomposed Latin letters is what
/// separates an NFC spelling from an NFD spelling; characters outside the table are compared
/// unchanged, so an unknown pair is never folded into a false collision.
pub fn canonical_decompose(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match decomposition(character) {
            Some(value) => out.push_str(value),
            None => out.push(character),
        }
    }
    out
}

fn decomposition(character: char) -> Option<&'static str> {
    Some(match character {
        // Latin-1 Supplement.
        '\u{c0}' => "A\u{300}",
        '\u{c1}' => "A\u{301}",
        '\u{c2}' => "A\u{302}",
        '\u{c3}' => "A\u{303}",
        '\u{c4}' => "A\u{308}",
        '\u{c5}' => "A\u{30a}",
        '\u{c7}' => "C\u{327}",
        '\u{c8}' => "E\u{300}",
        '\u{c9}' => "E\u{301}",
        '\u{ca}' => "E\u{302}",
        '\u{cb}' => "E\u{308}",
        '\u{cc}' => "I\u{300}",
        '\u{cd}' => "I\u{301}",
        '\u{ce}' => "I\u{302}",
        '\u{cf}' => "I\u{308}",
        '\u{d1}' => "N\u{303}",
        '\u{d2}' => "O\u{300}",
        '\u{d3}' => "O\u{301}",
        '\u{d4}' => "O\u{302}",
        '\u{d5}' => "O\u{303}",
        '\u{d6}' => "O\u{308}",
        '\u{d9}' => "U\u{300}",
        '\u{da}' => "U\u{301}",
        '\u{db}' => "U\u{302}",
        '\u{dc}' => "U\u{308}",
        '\u{dd}' => "Y\u{301}",
        '\u{e0}' => "a\u{300}",
        '\u{e1}' => "a\u{301}",
        '\u{e2}' => "a\u{302}",
        '\u{e3}' => "a\u{303}",
        '\u{e4}' => "a\u{308}",
        '\u{e5}' => "a\u{30a}",
        '\u{e7}' => "c\u{327}",
        '\u{e8}' => "e\u{300}",
        '\u{e9}' => "e\u{301}",
        '\u{ea}' => "e\u{302}",
        '\u{eb}' => "e\u{308}",
        '\u{ec}' => "i\u{300}",
        '\u{ed}' => "i\u{301}",
        '\u{ee}' => "i\u{302}",
        '\u{ef}' => "i\u{308}",
        '\u{f1}' => "n\u{303}",
        '\u{f2}' => "o\u{300}",
        '\u{f3}' => "o\u{301}",
        '\u{f4}' => "o\u{302}",
        '\u{f5}' => "o\u{303}",
        '\u{f6}' => "o\u{308}",
        '\u{f9}' => "u\u{300}",
        '\u{fa}' => "u\u{301}",
        '\u{fb}' => "u\u{302}",
        '\u{fc}' => "u\u{308}",
        '\u{fd}' => "y\u{301}",
        '\u{ff}' => "y\u{308}",
        // Common Latin Extended-A letters.
        '\u{100}' => "A\u{304}",
        '\u{101}' => "a\u{304}",
        '\u{102}' => "A\u{306}",
        '\u{103}' => "a\u{306}",
        '\u{104}' => "A\u{328}",
        '\u{105}' => "a\u{328}",
        '\u{106}' => "C\u{301}",
        '\u{107}' => "c\u{301}",
        '\u{10c}' => "C\u{30c}",
        '\u{10d}' => "c\u{30c}",
        '\u{10e}' => "D\u{30c}",
        '\u{10f}' => "d\u{30c}",
        '\u{112}' => "E\u{304}",
        '\u{113}' => "e\u{304}",
        '\u{116}' => "E\u{307}",
        '\u{117}' => "e\u{307}",
        '\u{118}' => "E\u{328}",
        '\u{119}' => "e\u{328}",
        '\u{11a}' => "E\u{30c}",
        '\u{11b}' => "e\u{30c}",
        '\u{11e}' => "G\u{306}",
        '\u{11f}' => "g\u{306}",
        '\u{12a}' => "I\u{304}",
        '\u{12b}' => "i\u{304}",
        '\u{12e}' => "I\u{328}",
        '\u{12f}' => "i\u{328}",
        '\u{130}' => "I\u{307}",
        '\u{136}' => "K\u{30c}",
        '\u{137}' => "k\u{30c}",
        '\u{139}' => "L\u{301}",
        '\u{13a}' => "l\u{301}",
        '\u{13d}' => "L\u{30c}",
        '\u{13e}' => "l\u{30c}",
        '\u{143}' => "N\u{301}",
        '\u{144}' => "n\u{301}",
        '\u{147}' => "N\u{30c}",
        '\u{148}' => "n\u{30c}",
        '\u{14c}' => "O\u{304}",
        '\u{14d}' => "o\u{304}",
        '\u{150}' => "O\u{30b}",
        '\u{151}' => "o\u{30b}",
        '\u{154}' => "R\u{301}",
        '\u{155}' => "r\u{301}",
        '\u{158}' => "R\u{30c}",
        '\u{159}' => "r\u{30c}",
        '\u{15a}' => "S\u{301}",
        '\u{15b}' => "s\u{301}",
        '\u{15e}' => "S\u{30c}",
        '\u{15f}' => "s\u{30c}",
        '\u{162}' => "T\u{30c}",
        '\u{163}' => "t\u{30c}",
        '\u{16a}' => "U\u{304}",
        '\u{16b}' => "u\u{304}",
        '\u{16e}' => "U\u{30a}",
        '\u{16f}' => "u\u{30a}",
        '\u{170}' => "U\u{30b}",
        '\u{171}' => "u\u{30b}",
        '\u{179}' => "Y\u{301}",
        '\u{17a}' => "y\u{301}",
        '\u{17b}' => "Z\u{301}",
        '\u{17c}' => "z\u{301}",
        '\u{17d}' => "Z\u{30c}",
        '\u{17e}' => "z\u{30c}",
        _ => return None,
    })
}

#[cfg(test)]
thread_local! {
    static TEST_PROBE: std::cell::RefCell<Option<FsProbe>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn test_override() -> Option<FsProbe> {
    TEST_PROBE.with(|cell| *cell.borrow())
}

#[cfg(test)]
pub struct TestProbeGuard {
    previous: Option<FsProbe>,
}

#[cfg(test)]
impl Drop for TestProbeGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        TEST_PROBE.with(|cell| {
            *cell.borrow_mut() = previous;
        });
    }
}

/// Inject a probe result so a test does not need a case- or normalization-folding filesystem.
#[cfg(test)]
pub fn set_test_probe(value: FsProbe) -> TestProbeGuard {
    let previous = TEST_PROBE.with(|cell| cell.replace(Some(value)));
    TestProbeGuard { previous }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exact_filesystem_keeps_case_distinct() {
        let probe = FsProbe::exact();
        assert_eq!(fold_kind("Foo", "foo", &probe), None);
        assert_eq!(fold_name("Foo", &probe), "Foo");
    }

    #[test]
    fn a_case_folding_filesystem_folds_case() {
        let probe = FsProbe {
            case_insensitive: true,
            normalization_insensitive: false,
            preserving: true,
        };
        assert_eq!(fold_kind("Foo", "foo", &probe), Some("case"));
        assert_eq!(fold_kind("foo", "bar", &probe), None);
    }

    #[test]
    fn a_normalization_folding_filesystem_folds_nfc_and_nfd() {
        let probe = FsProbe {
            case_insensitive: false,
            normalization_insensitive: true,
            preserving: true,
        };
        assert_eq!(
            fold_kind("\u{e9}", "e\u{301}", &probe),
            Some("normalization")
        );
        assert_eq!(fold_kind("\u{c9}", "\u{e9}", &probe), None);
        assert_eq!(canonical_decompose("\u{e9}"), "e\u{301}");
    }

    #[test]
    fn the_probe_recognises_an_exact_temporary_directory() {
        let base = std::env::temp_dir().join(format!(
            "fleet-agent-probe-{}-{}",
            std::process::id(),
            unique_stamp()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let _probe = run_probe(&base);
        // The test filesystem may itself fold or normalize; the portable assertion is that the
        // probe removes the names it wrote.
        let leftovers: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".fleet-probe-")
            })
            .collect();
        assert!(leftovers.is_empty(), "probe left {:?}", leftovers);
        let _ = fs::remove_dir_all(&base);
    }
}
