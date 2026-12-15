//! File search: plocate where its database covers the configured roots,
//! otherwise a built-in in-memory index that is rebuilt in the background.
//!
//! Query semantics are Spotlight-like: every word must occur somewhere in the
//! path (case-insensitive); matches in the file name rank above matches that
//! only occur in parent directories.

use crate::config::{FileBackend, Search as SearchConfig};
use crate::paths;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// Hard cap for the built-in index to bound memory usage.
const MAX_INDEX_ENTRIES: usize = 2_000_000;
/// plocate falls back to a linear scan of the whole database for patterns
/// shorter than a trigram, which takes seconds on large databases.
const PLOCATE_MIN_WORD: usize = 3;
const PLOCATE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
pub struct FileHit {
    pub path: PathBuf,
    pub is_dir: bool,
    pub score: f64,
}

/// Settings relevant for filtering, resolved once per configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct FileFilter {
    pub roots: Vec<PathBuf>,
    pub exclude: Vec<String>,
    pub include_hidden: bool,
    pub include_directories: bool,
}

impl FileFilter {
    pub fn from_config(cfg: &SearchConfig) -> FileFilter {
        let mut roots: Vec<PathBuf> = cfg.file_roots.iter().map(|r| paths::expand_tilde(r.trim())).collect();
        roots.sort();
        roots.dedup();
        FileFilter {
            roots,
            exclude: cfg.exclude.clone(),
            include_hidden: cfg.include_hidden,
            include_directories: cfg.include_directories,
        }
    }

    fn excluded_name(&self, name: &str) -> bool {
        (!self.include_hidden && name.starts_with('.')) || self.exclude.iter().any(|e| e == name)
    }

    /// Root the path lives under, if it passes the hidden/exclude rules.
    fn accepts(&self, path: &str) -> bool {
        let p = Path::new(path);
        let Some(root) = self.roots.iter().find(|r| p.starts_with(r)) else {
            return false;
        };
        let Ok(rel) = p.strip_prefix(root) else { return false };
        if rel.as_os_str().is_empty() {
            return false;
        }
        !rel.components().any(|c| self.excluded_name(&c.as_os_str().to_string_lossy()))
    }
}

/// Lowercased query words.
pub fn query_words(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

fn contains_ci(hay: &str, needle_lower: &str) -> bool {
    if hay.is_ascii() && needle_lower.is_ascii() {
        let (h, n) = (hay.as_bytes(), needle_lower.as_bytes());
        n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
    } else {
        hay.to_lowercase().contains(needle_lower)
    }
}

fn basename(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

/// Relevance of a path that is known to contain every query word.
pub fn score_path(path: &str, words: &[String]) -> f64 {
    score_name(&basename(path).to_lowercase(), path.matches('/').count(), words, &words.join(" "))
}

/// The same from the lowercased file name and the number of '/' in the path.
fn score_name(name: &str, depth: usize, words: &[String], joined: &str) -> f64 {
    let stem = name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(name);
    let mut score = 0.0;
    let in_name = words.iter().filter(|w| name.contains(w.as_str())).count();
    score += 60.0 * in_name as f64 / words.len().max(1) as f64;
    if in_name == words.len() {
        score += 40.0;
    }
    for w in words {
        if name.starts_with(w.as_str()) {
            score += 15.0;
        } else if name
            .split(|c: char| !c.is_alphanumeric())
            .any(|nw| !nw.is_empty() && nw.starts_with(w.as_str()))
        {
            score += 10.0;
        }
    }
    // "lecture notes" == "Lecture Notes.pdf" / "lecture_notes.md"
    if stem == joined
        || stem
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .eq(words.iter().map(String::as_str))
    {
        score += 80.0;
    }
    score - (depth as f64).min(20.0)
}

/// Filters candidates, ranks them and verifies the best ones still exist.
pub fn rank(candidates: impl IntoIterator<Item = (String, Option<bool>)>, words: &[String], filter: &FileFilter, limit: usize) -> Vec<FileHit> {
    let mut scored: Vec<(f64, String, Option<bool>)> = candidates
        .into_iter()
        .filter(|(p, _)| filter.accepts(p) && words.iter().all(|w| contains_ci(p, w)))
        .map(|(p, d)| (score_path(&p, words), p, d))
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len())));
    verify(scored.into_iter().take(limit * 4), filter, limit)
}

/// Stats only a bounded number of top candidates: plocate results can be
/// stale, and the index may predate a deletion.
fn verify(top: impl Iterator<Item = (f64, String, Option<bool>)>, filter: &FileFilter, limit: usize) -> Vec<FileHit> {
    let week_ago = SystemTime::now() - Duration::from_secs(7 * 86_400);
    let mut hits = Vec::with_capacity(limit);
    for (score, path, is_dir) in top {
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        let is_dir = is_dir.unwrap_or(meta.is_dir());
        if is_dir && !filter.include_directories {
            continue;
        }
        let recent = meta.modified().is_ok_and(|m| m > week_ago);
        hits.push(FileHit {
            path: PathBuf::from(path),
            is_dir,
            score: score + if recent { 8.0 } else { 0.0 },
        });
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits.truncate(limit);
    hits
}

// ---------------------------------------------------------------- built-in

/// One file or directory of the built-in index. The path is the chain of
/// names up to a root; parents always come before their children.
#[derive(Debug, Clone, Copy)]
struct Node {
    parent: u32,
    name: u32,
    lower: u32,
    name_len: u16,
    is_dir: bool,
}

const NO_PARENT: u32 = u32::MAX;
/// Mask bit for subtrees of roots the search did not ask for; the bits below are query words.
const OTHER_ROOT: u32 = 1 << 31;
/// Separates names in the lowercase arena, so a word without '/' can never
/// match across two names.
const SEP: u8 = b'/';

/// Every path under the roots as a tree of names: about a fifth of the
/// memory of full paths, and a search only scans the names once.
#[derive(Debug, Default)]
pub struct BuiltinIndex {
    nodes: Vec<Node>,
    names: String,
    lower: Vec<u8>,
    pub built_at: Option<Instant>,
    pub filter: Option<FileFilter>,
}

impl BuiltinIndex {
    pub fn len(&self) -> usize {
        self.nodes.iter().filter(|n| n.parent != NO_PARENT).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn push(&mut self, parent: u32, name: &str, is_dir: bool) -> u32 {
        let lower_name = name.to_lowercase();
        let node = Node {
            parent,
            name: self.names.len() as u32,
            lower: self.lower.len() as u32,
            name_len: name.len().min(u16::MAX as usize) as u16,
            is_dir,
        };
        self.names.push_str(name);
        self.lower.extend_from_slice(lower_name.as_bytes());
        self.lower.push(SEP);
        self.nodes.push(node);
        (self.nodes.len() - 1) as u32
    }

    fn name(&self, n: &Node) -> &str {
        &self.names[n.name as usize..n.name as usize + n.name_len as usize]
    }

    /// Full path of node `i`.
    fn path(&self, i: u32) -> String {
        let mut chain = Vec::with_capacity(16);
        let mut cur = i;
        while cur != NO_PARENT {
            let n = &self.nodes[cur as usize];
            chain.push(self.name(n));
            cur = n.parent;
        }
        let mut out = String::with_capacity(chain.iter().map(|s| s.len() + 1).sum());
        for (k, part) in chain.iter().rev().enumerate() {
            if k > 0 && !out.ends_with('/') {
                out.push('/');
            }
            out.push_str(part);
        }
        out
    }

    /// Walks all roots depth-first. Other file systems (network mounts,
    /// FUSE) are not descended into, symlinks are not followed.
    pub fn build(filter: &FileFilter, cancel: &AtomicBool) -> BuiltinIndex {
        use std::os::unix::fs::MetadataExt;
        let mut idx = BuiltinIndex::default();
        let mut entries = 0usize;
        'roots: for root in &filter.roots {
            let Ok(meta) = std::fs::metadata(root) else { continue };
            if !meta.is_dir() {
                continue;
            }
            let dev = meta.dev();
            let root_node = idx.push(NO_PARENT, &root.to_string_lossy(), true);
            let mut stack = vec![(root_node, root.clone())];
            while let Some((node, dir)) = stack.pop() {
                if cancel.load(Ordering::Relaxed) {
                    break 'roots;
                }
                let Ok(rd) = std::fs::read_dir(&dir) else { continue };
                for e in rd.flatten() {
                    let file_name = e.file_name();
                    let Some(name) = file_name.to_str() else { continue };
                    if filter.excluded_name(name) {
                        continue;
                    }
                    let Ok(ft) = e.file_type() else { continue };
                    let is_dir = ft.is_dir() && e.metadata().is_ok_and(|m| m.dev() == dev);
                    // A mount point of another file system stays findable, just not its contents.
                    let child = idx.push(node, name, ft.is_dir());
                    entries += 1;
                    if entries >= MAX_INDEX_ENTRIES {
                        break 'roots;
                    }
                    if is_dir {
                        stack.push((child, e.path()));
                    }
                }
            }
        }
        idx.nodes.shrink_to_fit();
        idx.names.shrink_to_fit();
        idx.lower.shrink_to_fit();
        idx.built_at = Some(Instant::now());
        idx.filter = Some(filter.clone());
        idx
    }

    fn lower_name(&self, n: &Node, next: Option<&Node>) -> &str {
        let end = next.map_or(self.lower.len(), |m| m.lower as usize) - 1;
        std::str::from_utf8(&self.lower[n.lower as usize..end]).unwrap_or("")
    }

    pub fn search(&self, words: &[String], filter: &FileFilter, limit: usize) -> Vec<FileHit> {
        if words.is_empty() {
            return Vec::new();
        }
        // Words with a '/' span names; they are checked on the full path.
        let (spanning, plain): (Vec<&String>, Vec<&String>) = words.iter().take(OTHER_ROOT.trailing_zeros() as usize).partition(|w| w.contains('/'));
        let full: u32 = (1u32 << plain.len()) - 1;
        let mut mask = vec![0u32; self.nodes.len()];
        for (bit, w) in plain.iter().enumerate() {
            let finder = memchr::memmem::Finder::new(w.as_bytes());
            // Hits come in arena order, so does the node they fall into.
            let mut node = 0usize;
            for pos in finder.find_iter(&self.lower) {
                let pos = pos as u32;
                while node + 1 < self.nodes.len() && self.nodes[node + 1].lower <= pos {
                    node += 1;
                }
                mask[node] |= 1 << bit;
            }
        }
        // Depth = number of '/' in the path, for the score.
        let mut depth = vec![0u16; self.nodes.len()];
        let joined = words.join(" ");
        // Only the best few are ever looked at; no need to sort the rest.
        let keep = limit * 8;
        let mut scored: Vec<(f64, u32)> = Vec::new();
        // Nodes that match only through a parent directory ("re" in
        // "Rechnungen/…") score exactly -depth, so per depth the first
        // `keep` are enough. Short queries match whole subtrees this way.
        let mut inherited: Vec<Vec<u32>> = Vec::new();
        for i in 0..self.nodes.len() {
            let n = &self.nodes[i];
            if n.parent == NO_PARENT {
                // Only the roots the caller asked for.
                if !filter.roots.iter().any(|r| r.as_os_str() == self.name(n)) {
                    mask[i] |= OTHER_ROOT;
                }
                depth[i] = self.name(n).trim_end_matches('/').matches('/').count() as u16;
                continue;
            }
            let p = n.parent as usize;
            let own = mask[i];
            mask[i] |= mask[p];
            depth[i] = depth[p] + 1;
            if mask[i] & (full | OTHER_ROOT) != full {
                continue;
            }
            if own == 0 && spanning.is_empty() {
                let d = depth[i] as usize;
                if inherited.len() <= d {
                    inherited.resize_with(d + 1, Vec::new);
                }
                if inherited[d].len() < keep {
                    inherited[d].push(i as u32);
                }
                continue;
            }
            if !spanning.is_empty() && !spanning.iter().all(|w| contains_ci(&self.path(i as u32), w)) {
                continue;
            }
            let name = self.lower_name(n, self.nodes.get(i + 1));
            scored.push((score_name(name, depth[i] as usize, words, &joined), i as u32));
        }
        for (d, nodes) in inherited.iter().enumerate() {
            scored.extend(nodes.iter().map(|&i| (-(d.min(20) as f64), i)));
        }
        let order = |a: &(f64, u32), b: &(f64, u32)| b.0.total_cmp(&a.0).then_with(|| depth[a.1 as usize].cmp(&depth[b.1 as usize]));
        if scored.len() > keep {
            scored.select_nth_unstable_by(keep, order);
            scored.truncate(keep);
        }
        scored.sort_by(order);
        let top = scored
            .into_iter()
            .map(|(score, i)| (score, self.path(i), Some(self.nodes[i as usize].is_dir)))
            .filter(|(_, p, _)| filter.accepts(p) && words.iter().all(|w| contains_ci(p, w)))
            .take(limit * 4);
        verify(top, filter, limit)
    }
}

// ----------------------------------------------------------------- plocate

pub fn plocate_path() -> Option<PathBuf> {
    paths::find_executable("plocate")
}

/// Runs plocate, killing it when `stale()` turns true or after a timeout.
fn run_plocate(bin: &Path, patterns: &[String], limit: usize, stale: &dyn Fn() -> bool) -> Result<Vec<String>, String> {
    if stale() {
        return Err("superseded".into());
    }
    let mut child = Command::new(bin)
        .args(["-i", "-0", "-l", &limit.to_string(), "--"])
        .args(patterns)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("plocate: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("plocate: no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if stale() || start.elapsed() > PLOCATE_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(if stale() { "superseded".into() } else { "plocate timed out".into() });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(3)),
            Err(e) => return Err(format!("plocate: {e}")),
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let out = reader.join().unwrap_or_default();
    // Exit status 1 just means "no matches".
    if !status.success() && status.code() != Some(1) {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        return Err(format!("plocate failed: {}", err.trim()));
    }
    Ok(out
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect())
}

/// Whether the plocate database actually contains files below `root`
/// (on btrfs, `/home` is often pruned as a bind mount by updatedb).
pub fn plocate_covers(bin: &Path, root: &Path) -> bool {
    let Ok(read) = std::fs::read_dir(root) else { return false };
    let root_str = format!("{}/", root.display());
    let children: Vec<PathBuf> = read
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
        .take(4)
        .collect();
    if children.is_empty() {
        return true;
    }
    children.iter().any(|child| {
        let pattern = child.to_string_lossy().into_owned();
        run_plocate(bin, &[pattern], 20, &|| false).is_ok_and(|lines| lines.iter().any(|l| l.starts_with(&root_str)))
    })
}

pub fn plocate_search(bin: &Path, root: &Path, words: &[String], filter: &FileFilter, limit: usize, stale: &dyn Fn() -> bool) -> Result<Vec<FileHit>, String> {
    let mut patterns: Vec<String> = words.iter().filter(|w| w.chars().count() >= PLOCATE_MIN_WORD).cloned().collect();
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    patterns.push(format!("{}/", root.display()));
    let lines = run_plocate(bin, &patterns, 3000, stale)?;
    Ok(rank(lines.into_iter().map(|l| (l, None)), words, filter, limit))
}

/// Which backend serves a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootBackend {
    Plocate,
    Builtin,
}

pub fn choose_backend(mode: FileBackend, plocate: Option<&Path>, covers: impl FnOnce(&Path) -> bool) -> RootBackend {
    match (mode, plocate) {
        (FileBackend::Builtin, _) | (_, None) => RootBackend::Builtin,
        (FileBackend::Plocate, Some(_)) => RootBackend::Plocate,
        (FileBackend::Auto, Some(bin)) => {
            if covers(bin) {
                RootBackend::Plocate
            } else {
                RootBackend::Builtin
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn filter(root: &Path) -> FileFilter {
        FileFilter {
            roots: vec![root.to_path_buf()],
            exclude: vec!["node_modules".into()],
            include_hidden: false,
            include_directories: true,
        }
    }

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for f in [
            "Uni/Lecture Notes.pdf",
            "Uni/lecture/notes.md",
            "Uni/Crypto/rsa-lecture-notes-week3.pdf",
            "Uni/random.txt",
            "proj/node_modules/lecture-notes/index.js",
            ".hidden/lecture notes.txt",
            "Ünïcode/Übung Notizen.pdf",
        ] {
            let p = d.path().join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        d
    }

    fn rel(d: &Path, hits: &[FileHit]) -> Vec<String> {
        hits.iter().map(|h| h.path.strip_prefix(d).unwrap().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn scoring_prefers_name_matches() {
        let w = query_words("lecture notes");
        assert!(score_path("/a/Uni/Lecture Notes.pdf", &w) > score_path("/a/Uni/lecture/notes.md", &w));
        assert!(score_path("/a/Uni/lecture_notes.md", &w) > score_path("/a/Uni/Crypto/rsa-lecture-notes-week3.pdf", &w));
    }

    #[test]
    fn builtin_index_matches_words_across_names_and_slashes() {
        let d = tree();
        let f = filter(d.path());
        let idx = BuiltinIndex::build(&f, &AtomicBool::new(false));
        // Roots are not entries; hidden and excluded names are left out.
        assert_eq!(idx.len(), 10);
        // One word in a directory name, one in the file name.
        let hits = rel(d.path(), &idx.search(&query_words("crypto week3"), &f, 10));
        assert_eq!(hits, vec!["Uni/Crypto/rsa-lecture-notes-week3.pdf"]);
        // A word with a slash spans two names.
        let hits = rel(d.path(), &idx.search(&query_words("uni/lecture"), &f, 10));
        assert!(hits.contains(&"Uni/lecture/notes.md".to_string()) && hits.contains(&"Uni/Lecture Notes.pdf".to_string()));
        assert!(!hits.iter().any(|h| h.contains("Crypto")));
        // A word never matches across the end of one name and the start of the next.
        assert!(idx.search(&query_words("unilecture"), &f, 10).is_empty());
        let cancelled = BuiltinIndex::build(&f, &AtomicBool::new(true));
        assert!(cancelled.is_empty());
    }

    /// The index must rank exactly like scoring every path, also when only
    /// a parent directory matches and the result list is cut short.
    #[test]
    fn builtin_index_ranks_like_scoring_every_path() {
        let d = tempfile::tempdir().unwrap();
        let mut all = Vec::new();
        for a in ["Rechnungen", "Archiv", "pre-2020", "x"] {
            for b in ["2023", "Belege", "rest", "y"] {
                for c in ["rechnung.pdf", "Re Mail.txt", "foto.jpg", "a/b/c/deep-re.md", "z.txt"] {
                    let p = d.path().join(a).join(b).join(c);
                    fs::create_dir_all(p.parent().unwrap()).unwrap();
                    fs::write(&p, "x").unwrap();
                    all.push(p);
                }
            }
        }
        let f = filter(d.path());
        let idx = BuiltinIndex::build(&f, &AtomicBool::new(false));
        let mut paths: Vec<(String, Option<bool>)> = Vec::new();
        for p in &all {
            for anc in p.ancestors().take_while(|a| *a != d.path()) {
                let s = anc.to_string_lossy().into_owned();
                if !paths.iter().any(|(q, _)| *q == s) {
                    paths.push((s, Some(anc.is_dir())));
                }
            }
        }
        for q in ["re", "r", "ch", "re pdf", "belege re"] {
            let words = query_words(q);
            for limit in [1, 3, 10, 40] {
                let scores = |h: &[FileHit]| h.iter().map(|h| h.score).collect::<Vec<_>>();
                let got = idx.search(&words, &f, limit);
                let want = rank(paths.clone(), &words, &f, limit);
                assert_eq!(scores(&got), scores(&want), "{q:?} limit {limit}");
                assert!(
                    got.iter()
                        .all(|h| words.iter().all(|w| h.path.to_string_lossy().to_lowercase().contains(w.as_str())))
                );
            }
        }
    }

    #[test]
    fn builtin_index_searches_only_the_asked_root() {
        let (a, b) = (tree(), tree());
        let mut both = filter(a.path());
        both.roots.push(b.path().to_path_buf());
        let idx = BuiltinIndex::build(&both, &AtomicBool::new(false));
        let only_b = filter(b.path());
        let hits = idx.search(&query_words("notes"), &only_b, 10);
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|h| h.path.starts_with(b.path())));
    }

    #[test]
    fn builtin_index_finds_ranks_and_filters() {
        let d = tree();
        let f = filter(d.path());
        let idx = BuiltinIndex::build(&f, &AtomicBool::new(false));
        let hits = idx.search(&query_words("lecture notes"), &f, 10);
        let names = rel(d.path(), &hits);
        assert_eq!(names[0], "Uni/Lecture Notes.pdf");
        assert!(names.contains(&"Uni/lecture/notes.md".to_string()));
        assert!(names.iter().all(|n| !n.contains("node_modules") && !n.starts_with(".hidden")));
    }

    #[test]
    fn unicode_and_case_insensitive() {
        let d = tree();
        let f = filter(d.path());
        let idx = BuiltinIndex::build(&f, &AtomicBool::new(false));
        assert_eq!(rel(d.path(), &idx.search(&query_words("übung"), &f, 5)), vec!["Ünïcode/Übung Notizen.pdf"]);
    }

    #[test]
    fn hidden_files_on_request_and_directories_toggle() {
        let d = tree();
        let mut f = filter(d.path());
        f.include_hidden = true;
        let idx = BuiltinIndex::build(&f, &AtomicBool::new(false));
        assert!(rel(d.path(), &idx.search(&query_words("lecture notes"), &f, 20)).contains(&".hidden/lecture notes.txt".to_string()));

        f.include_directories = false;
        let hits = idx.search(&query_words("lecture"), &f, 20);
        assert!(hits.iter().all(|h| !h.is_dir));
        f.include_directories = true;
        let hits = idx.search(&query_words("lecture"), &f, 20);
        assert!(hits.iter().any(|h| h.is_dir));
    }

    #[test]
    fn vanished_files_are_dropped() {
        let d = tree();
        let f = filter(d.path());
        let idx = BuiltinIndex::build(&f, &AtomicBool::new(false));
        fs::remove_file(d.path().join("Uni/random.txt")).unwrap();
        assert!(idx.search(&query_words("random"), &f, 5).is_empty());
    }

    #[test]
    fn paths_outside_roots_are_rejected() {
        let f = filter(Path::new("/home/someone"));
        assert!(!f.accepts("/etc/passwd"));
        assert!(!f.accepts("/home/someone"));
        assert!(!f.accepts("/home/someone/.config/x"));
        assert!(f.accepts("/home/someone/docs/x"));
        assert!(!f.accepts("/home/someoneelse/docs/x"));
    }

    #[test]
    fn cancelled_build_stops_early() {
        let d = tree();
        let idx = BuiltinIndex::build(&filter(d.path()), &AtomicBool::new(true));
        assert!(idx.len() < 3);
    }

    #[test]
    fn backend_choice() {
        let bin = Path::new("/usr/bin/plocate");
        assert_eq!(choose_backend(FileBackend::Auto, None, |_| true), RootBackend::Builtin);
        assert_eq!(choose_backend(FileBackend::Auto, Some(bin), |_| true), RootBackend::Plocate);
        assert_eq!(choose_backend(FileBackend::Auto, Some(bin), |_| false), RootBackend::Builtin);
        assert_eq!(choose_backend(FileBackend::Plocate, None, |_| true), RootBackend::Builtin);
        assert_eq!(choose_backend(FileBackend::Builtin, Some(bin), |_| true), RootBackend::Builtin);
    }

    #[test]
    fn plocate_integration_when_available() {
        let Some(bin) = plocate_path() else { return };
        let root = Path::new("/usr/share/applications");
        if !plocate_covers(&bin, root) {
            return;
        }
        let f = FileFilter {
            roots: vec![root.into()],
            exclude: vec![],
            include_hidden: false,
            include_directories: true,
        };
        let hits = plocate_search(&bin, root, &query_words("desktop"), &f, 5, &|| false).unwrap();
        assert!(hits.iter().all(|h| h.path.starts_with(root)));
        // Short words never reach plocate (they would force a linear scan).
        assert!(plocate_search(&bin, root, &query_words("de"), &f, 5, &|| false).unwrap().is_empty());
        // A stale query is aborted.
        assert!(plocate_search(&bin, root, &query_words("desktop"), &f, 5, &|| true).is_err());
    }
}
