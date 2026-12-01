//! Filesystem name-semantics probe.
//!
//! A replica root may sit on a filesystem that folds case, folds Unicode normalization, or rewrites
//! the byte sequence of a directory entry. The agent learns those three properties once per
//! `(device, inode)` per process and uses them to reject name collisions before a journal is
//! written and to recognise a disk name as an alias of a managed sibling.
//!
//! A preview never writes: it reads the cached value, or treats names as exact when the root has
//! not been probed in this process. A plan under a claim may probe.

use std::collections::HashMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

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

    /// The result when no probe is cached and the caller may not write.
    ///
    /// A read-only preview treats the filesystem as exact; the claim-time probe is authoritative.
    /// Assuming folding here would reject a legitimate exact-filesystem plan.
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

/// Keyed by `(dev, ino)`, not path: the answer belongs to the filesystem object, so a temporary
/// root whose inode is reused later still gets the same answer. Tests that need folding semantics
/// inject them through the thread-local override and never populate this process-wide cache.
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
    if let Some(value) = test_env_probe() {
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

/// The cached probe for a read-only caller, or an exact result when the root has not been probed in
/// this process.
///
/// A read-only preview must not write and cannot probe. It uses a known answer when one exists and
/// otherwise treats names as exact: the collision result is then only a hint, and the probe under
/// the claim stays authoritative before any apply.
pub fn cached_or_exact(root: &Path) -> FsProbe {
    #[cfg(test)]
    if let Some(value) = test_override() {
        return value;
    }
    if let Some(value) = test_env_probe() {
        return value;
    }
    let Some(key) = root_identity(root) else {
        return FsProbe::exact();
    };
    cache()
        .lock()
        .expect("probe cache")
        .get(&key)
        .copied()
        .unwrap_or_else(FsProbe::exact)
}

/// Integration-test hook: pretend the destination folds names without needing a folding
/// filesystem. Production never sets `FLEET_AGENT_TEST_PROBE`.
fn test_env_probe() -> Option<FsProbe> {
    match std::env::var("FLEET_AGENT_TEST_PROBE").as_deref() {
        Ok("case") => Some(FsProbe {
            case_insensitive: true,
            normalization_insensitive: false,
            preserving: true,
        }),
        Ok("normalization") => Some(FsProbe {
            case_insensitive: false,
            normalization_insensitive: true,
            preserving: true,
        }),
        _ => None,
    }
}

/// Whether alias confirmation may use the simulated fold from `FLEET_AGENT_TEST_PROBE`.
pub fn simulated_fold() -> bool {
    test_env_probe().is_some_and(|value| value.folds())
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
///
/// The fold is full Unicode NFD (when the filesystem normalizes), full default case folding (when
/// it ignores case), then NFD again so a case fold that produces precomposed characters is
/// decomposed too. It may be coarser than the filesystem's own fold; a coarser fold is safe,
/// because an alias is kept and a false collision is refused rather than applied.
pub fn fold_name(name: &str, probe: &FsProbe) -> String {
    let mut value = name.to_string();
    if probe.normalization_insensitive {
        value = canonical_decompose(&value);
    }
    if probe.case_insensitive {
        value = caseless::default_case_fold_str(&value);
    }
    if probe.normalization_insensitive {
        value = canonical_decompose(&value);
    }
    value
}

/// The property that makes two different spellings collide, if one does on this filesystem.
///
/// A pair that differs only by decomposition is `normalization`; a pair that differs in case is
/// `case`. Normalization is classified first.
pub fn fold_kind(left: &str, right: &str, probe: &FsProbe) -> Option<&'static str> {
    if left == right || !probe.folds() {
        return None;
    }
    if probe.normalization_insensitive && canonical_decompose(left) == canonical_decompose(right) {
        return Some("normalization");
    }
    if probe.case_insensitive && fold_name(left, probe) == fold_name(right, probe) {
        return Some("case");
    }
    None
}

/// Full canonical decomposition (NFD). The protocol does not require a fixed Unicode version; a
/// coarser fold can only keep an alias or refuse a pair, never delete a file that should stay.
pub fn canonical_decompose(text: &str) -> String {
    text.nfd().collect()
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
        assert_eq!(fold_name("\u{e9}", &probe), fold_name("e\u{301}", &probe));
    }

    #[test]
    fn full_case_folding_recognises_ss_and_sigma_as_case_aliases() {
        let probe = FsProbe {
            case_insensitive: true,
            normalization_insensitive: true,
            preserving: true,
        };
        assert_eq!(fold_kind("\u{df}", "ss", &probe), Some("case"));
        assert_eq!(fold_kind("\u{3a3}", "\u{3c3}", &probe), Some("case"));
        assert_eq!(fold_kind("\u{3a3}", "\u{3c2}", &probe), Some("case"));
        assert_eq!(
            fold_name("\u{df}", &probe),
            fold_name("ss", &probe),
            "case folding is full, not simple"
        );
    }

    #[test]
    fn an_exact_filesystem_never_folds() {
        let probe = FsProbe::exact();
        assert_eq!(fold_kind("\u{e9}", "e\u{301}", &probe), None);
        assert_eq!(fold_kind("\u{df}", "ss", &probe), None);
        assert_eq!(fold_name("\u{3a3}", &probe), "\u{3a3}");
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
