//! The archive: bounded ZIP access, entry classification, and the read result.

use crate::diagnostic::{Diagnostic, Tolerance};
use crate::error::BcfError;
use crate::markup::{self, Markup, ViewPointRef};
use crate::scene::{self, Scene};
use crate::version::BcfVersion;
use crate::xml;
use openbim_core::Detected;
use std::collections::HashMap;
use std::io::{Read, Seek};

/// Bounds applied while reading an archive.
///
/// BCF files arrive from third parties, so decompression is bounded rather
/// than trusted. A 5 MB archive of 44 real files expands to well under the
/// defaults; a zip bomb does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum total uncompressed bytes read from the archive.
    pub max_total_uncompressed: u64,
    /// Maximum uncompressed bytes for a single XML document.
    pub max_entry_uncompressed: u64,
    /// Maximum number of entries examined.
    pub max_entries: u64,
}

impl Default for Limits {
    /// 512 MiB total, 32 MiB per document, 100 000 entries.
    fn default() -> Self {
        Self {
            max_total_uncompressed: 512 * 1024 * 1024,
            max_entry_uncompressed: 32 * 1024 * 1024,
            max_entries: 100_000,
        }
    }
}

/// A BCF archive that has been read.
#[derive(Debug, Clone)]
pub struct BcfArchive {
    version: Detected<BcfVersion>,
    markups: Vec<Markup>,
    entries: Vec<String>,
    diagnostics: Vec<Diagnostic>,
    /// By the entry of the `.bcfv` document.
    scenes: HashMap<String, Scene>,
}

impl BcfArchive {
    /// The container version, with the evidence that established it.
    #[must_use]
    pub fn version(&self) -> &Detected<BcfVersion> {
        &self.version
    }

    /// Every topic that could be read, in archive order.
    pub fn topics(&self) -> impl Iterator<Item = &Markup> {
        self.markups.iter()
    }

    /// Number of topics read.
    #[must_use]
    pub fn topic_count(&self) -> usize {
        self.markups.len()
    }

    /// Every entry name in the archive, normalised to forward slashes.
    #[must_use]
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Everything the reader tolerated. Empty means the archive was
    /// spec-clean for every field this crate reads.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// The camera, visibility, colouring and clipping planes of a viewpoint of
    /// `topic`. `None` when its `.bcfv` document is missing or unreadable.
    #[must_use]
    pub fn scene(&self, topic: &Markup, viewpoint: &ViewPointRef) -> Option<&Scene> {
        let entry = self.entry(topic, viewpoint.viewpoint.as_deref()?)?;
        self.scenes.get(entry)
    }

    /// The archive entry a reference in `topic`'s markup names, such as a
    /// viewpoint's snapshot, for [`read_entry`][crate::read_entry]. `None`
    /// when the archive has no such entry.
    #[must_use]
    pub fn entry(&self, topic: &Markup, target: &str) -> Option<&str> {
        let relative = joined(&topic.entry, target);
        let named = |name: &str| self.entries.iter().find(|e| *e == name);
        named(&relative)
            .or_else(|| named(target))
            .map(String::as_str)
    }

    pub(crate) fn from_zip<R: Read + Seek>(
        mut zip: zip::ZipArchive<R>,
        limits: Limits,
    ) -> Result<Self, BcfError> {
        let mut diagnostics = Vec::new();
        let scan = scan_entries(&mut zip, limits, &mut diagnostics)?;
        let declared = read_declared_version(&mut zip, &scan, limits, &mut diagnostics);
        let (mut markups, observed) = read_markups(&mut zip, &scan, limits, &mut diagnostics);

        if markups.is_empty() {
            return Err(BcfError::NoTopics);
        }

        let version = BcfVersion::reconcile(declared, observed);
        if let Detected::Conflict { declared, observed } = version {
            diagnostics.push(Diagnostic::in_archive(Tolerance::VersionConflict {
                declared,
                observed,
            }));
        }

        diagnostics.extend(dangling_references(&markups, &scan.entries));
        let scenes = read_visualizations(
            &mut zip,
            &scan.entries,
            limits,
            &mut markups,
            &mut diagnostics,
        );

        Ok(Self {
            version,
            markups,
            entries: scan.entries,
            diagnostics,
            scenes,
        })
    }
}

/// Entry names and the indices of the documents worth opening.
struct Scan {
    entries: Vec<String>,
    /// `(zip index, normalised name)` for each markup document.
    markups: Vec<(usize, String)>,
    /// `(zip index, normalised name)` of `bcf.version`, when present.
    version: Option<(usize, String)>,
}

/// Walk the central directory once: normalise names, enforce safety and size
/// limits, and classify entries. Nothing is decompressed here.
fn scan_entries<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    limits: Limits,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Scan, BcfError> {
    // `zip.len()` comes from the attacker-controlled central directory, so it
    // is bounded rather than trusted — and widened, never truncated.
    let count = zip.len() as u64;
    if count > limits.max_entries {
        return Err(BcfError::LimitExceeded {
            limit: "entry count",
            allowed: limits.max_entries,
            requested: count,
        });
    }

    let mut scan = Scan {
        entries: Vec::with_capacity(zip.len()),
        markups: Vec::new(),
        version: None,
    };
    let mut declared_total: u64 = 0;

    for i in 0..zip.len() {
        // `by_index_raw` reads the header without decompressing the payload.
        let file = zip.by_index_raw(i).map_err(zip_err)?;
        // zip 9 decodes a name as UTF-8, else CP437 (every byte maps), so
        // this cannot fail on real archives; if it ever does, the central
        // directory is unreadable rather than one entry being skippable.
        let raw = file.name().map_err(zip_err)?.into_owned();
        if raw.contains('\\') {
            diagnostics.push(Diagnostic::in_archive(Tolerance::BackslashSeparator {
                name: raw.clone(),
            }));
        }
        // `enclosed_name()` is `None` exactly for absolute paths, drive
        // prefixes, and `..` traversal — all fatal, never tolerated.
        if file.enclosed_name().is_none() {
            return Err(BcfError::UnsafeEntry { name: raw });
        }
        let size = file.size();
        drop(file);

        let name = raw.replace('\\', "/");
        declared_total = declared_total.saturating_add(size);
        if declared_total > limits.max_total_uncompressed {
            return Err(BcfError::LimitExceeded {
                limit: "uncompressed size",
                allowed: limits.max_total_uncompressed,
                requested: declared_total,
            });
        }

        // Extensions are matched case-insensitively: writers in the corpus emit
        // `.BCF` and `.BCFZIP` as readily as lowercase.
        let lower = name.to_ascii_lowercase();
        // Clippy's case-sensitive-extension lint is a false positive here:
        // `lower` is already ASCII-lowercased on the line above.
        #[allow(clippy::case_sensitive_file_extension_comparisons)]
        if lower.ends_with(".bcf") {
            scan.markups.push((i, name.clone()));
        } else if lower.ends_with("bcf.version") {
            scan.version = Some((i, name.clone()));
        }
        scan.entries.push(name);
    }

    Ok(scan)
}

/// The version `bcf.version` declares, if it declares a version this crate
/// knows. Anything else is a tolerance, not a failure.
fn read_declared_version<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    scan: &Scan,
    limits: Limits,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<BcfVersion> {
    let Some((index, name)) = &scan.version else {
        diagnostics.push(Diagnostic::in_archive(Tolerance::MissingVersionEntry));
        return None;
    };

    let parsed = read_entry(zip, *index, limits)
        .ok()
        .and_then(|bytes| xml::parse(&bytes).ok());
    let Some(node) = parsed else {
        diagnostics.push(Diagnostic::in_archive(Tolerance::MissingVersionEntry));
        return None;
    };

    let raw = node.attr("VersionId").unwrap_or_default().to_string();
    if let Some(v) = BcfVersion::from_version_id(&raw) {
        Some(v)
    } else {
        diagnostics.push(Diagnostic::in_entry(
            name.clone(),
            Tolerance::UnknownVersionId { raw },
        ));
        None
    }
}

/// Read every markup document, and the oldest version any of them looks like.
///
/// Oldest wins: 2.0-only shapes are decisive evidence, and a mixed archive is
/// only readable if interpreted by its oldest member.
fn read_markups<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    scan: &Scan,
    limits: Limits,
    diagnostics: &mut Vec<Diagnostic>,
) -> (Vec<Markup>, Option<BcfVersion>) {
    let mut markups = Vec::new();
    let mut observed: Option<BcfVersion> = None;

    for (index, name) in &scan.markups {
        let bytes = match read_entry(zip, *index, limits) {
            Ok(b) => b,
            Err(e) => {
                diagnostics.push(Diagnostic::in_entry(
                    name.clone(),
                    Tolerance::UnreadableMarkup {
                        detail: e.to_string(),
                    },
                ));
                continue;
            }
        };
        let tree = match xml::parse(&bytes) {
            Ok(t) => t,
            Err(detail) => {
                diagnostics.push(Diagnostic::in_entry(
                    name.clone(),
                    Tolerance::UnreadableMarkup { detail },
                ));
                continue;
            }
        };
        if let Some(v) = markup::observe_version(&tree) {
            observed = Some(observed.map_or(v, |prev| prev.min(v)));
        }
        if let Some(m) = markup::interpret(name, &tree, diagnostics) {
            markups.push(m);
        }
    }

    (markups, observed)
}

/// Viewpoint and snapshot references naming an entry the archive does not
/// contain. Reported, never dropped: the reference is what the file says.
fn dangling_references(markups: &[Markup], entries: &[String]) -> Vec<Diagnostic> {
    let known: HashMap<&str, usize> = entry_index(entries);
    let mut out = Vec::new();

    for m in markups {
        for vp in &m.viewpoints {
            for target in [vp.viewpoint.as_deref(), vp.snapshot.as_deref()]
                .into_iter()
                .flatten()
            {
                if resolve(&known, &m.entry, target).is_none() {
                    out.push(Diagnostic::in_entry(
                        m.entry.clone(),
                        Tolerance::DanglingReference {
                            target: joined(&m.entry, target),
                        },
                    ));
                }
            }
        }
    }
    out
}

/// Read the `.bcfv` document behind every resolvable viewpoint reference.
///
/// Dangling references were already reported; an unreadable document is
/// reported here and leaves the reference without a visualization.
fn read_visualizations<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    entries: &[String],
    limits: Limits,
    markups: &mut [Markup],
    diagnostics: &mut Vec<Diagnostic>,
) -> HashMap<String, Scene> {
    let known = entry_index(entries);
    let mut scenes = HashMap::new();
    for m in markups.iter_mut() {
        for vp in &mut m.viewpoints {
            let Some(target) = vp.viewpoint.as_deref() else {
                continue;
            };
            let Some((index, name)) = resolve(&known, &m.entry, target) else {
                continue;
            };
            let parsed = read_entry(zip, index, limits)
                .map_err(|e| e.to_string())
                .and_then(|bytes| xml::parse(&bytes))
                .and_then(|tree| Ok((markup::interpret_visualization(&tree)?, tree)));
            match parsed {
                Ok((v, tree)) => {
                    vp.visualization = Some(v);
                    let scene = scene::interpret(&tree, name, |tolerance| {
                        diagnostics.push(Diagnostic::in_entry(m.entry.clone(), tolerance));
                    });
                    scenes.insert(name.to_owned(), scene);
                }
                Err(detail) => diagnostics.push(Diagnostic::in_entry(
                    m.entry.clone(),
                    Tolerance::UnreadableViewpoint {
                        target: name.to_string(),
                        detail,
                    },
                )),
            }
        }
    }
    scenes
}

/// Entry name to ZIP index. `entries` is in central-directory order, so the
/// position *is* the index.
fn entry_index(entries: &[String]) -> HashMap<&str, usize> {
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.as_str(), i))
        .collect()
}

/// A reference relative to the markup's directory, as an archive entry name.
fn joined(markup_entry: &str, target: &str) -> String {
    match markup_entry.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => format!("{dir}/{target}"),
        _ => target.to_string(),
    }
}

/// Find a referenced entry: relative to the markup first, then as an
/// archive-root path, which some writers emit.
fn resolve<'a>(
    known: &HashMap<&'a str, usize>,
    markup_entry: &str,
    target: &str,
) -> Option<(usize, &'a str)> {
    let relative = joined(markup_entry, target);
    known
        .get_key_value(relative.as_str())
        .or_else(|| known.get_key_value(target))
        .map(|(name, index)| (*index, *name))
}

pub(crate) fn read_entry<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    index: usize,
    limits: Limits,
) -> Result<Vec<u8>, BcfError> {
    let mut file = zip.by_index(index).map_err(zip_err)?;
    if file.size() > limits.max_entry_uncompressed {
        return Err(BcfError::LimitExceeded {
            limit: "entry size",
            allowed: limits.max_entry_uncompressed,
            requested: file.size(),
        });
    }
    // Read through a hard cap rather than trusting the declared size: the
    // central directory is attacker-controlled and can understate the payload.
    let cap = limits.max_entry_uncompressed;
    let mut buf = Vec::with_capacity(file.size().min(1 << 20) as usize);
    let read = (&mut file).take(cap + 1).read_to_end(&mut buf)?;
    if read as u64 > cap {
        return Err(BcfError::LimitExceeded {
            limit: "entry size",
            allowed: cap,
            requested: read as u64,
        });
    }
    Ok(buf)
}

fn zip_err(e: zip::result::ZipError) -> BcfError {
    match e {
        zip::result::ZipError::Io(source) => BcfError::Io { path: None, source },
        other => BcfError::NotAnArchive {
            detail: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limits_are_bounded_and_ordered() {
        let l = Limits::default();
        assert!(l.max_entry_uncompressed < l.max_total_uncompressed);
        assert!(l.max_entries > 0);
    }
}
