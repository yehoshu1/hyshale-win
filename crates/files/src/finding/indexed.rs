//! rust-explorer: searches answered by the rust-search service (plugins/rust-search), which knows every file name on its drives.
//! All of this runs on workers: the service can be busy and a disk asleep.

use super::local::{flip_layout, has_wildcards, matcher};
use super::scope::in_recycle_bin;
use super::*;
use std::collections::HashSet;
use winrust_common::search;

/// Hits on whole drives. `more`: what to say about those that were left out.
pub(super) struct Hits { pub(super) rows: Vec<Row>, pub(super) more: String }

/// Everything search: the user's words with quotes removed, or None for an empty query.
fn terms(q: &str) -> Option<String> {
    let terms: Vec<String> = q.split_whitespace().map(|w| w.replace('"', "")).filter(|w| !w.is_empty()).collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// The Everything query for files below `dir`: a trailing-backslash folder path and every word.
fn folder_query(dir: &Path, q: &str) -> Option<String> {
    let terms = terms(q)?;
    drive_of(dir)?;
    let shown = dir.to_str()?.replace('/', "\\");
    if shown.starts_with(r"\\?\") || shown.starts_with(r"\\.\") { return None; }
    let base = shown.trim_end_matches('\\');
    if base.is_empty() { return None; }
    let path = format!("{base}\\");
    let path = if path.contains(' ') { format!("\"{path}\"") } else { path };
    Some(format!("{path} {terms}"))
}

/// The Everything query for one drive or all drives.
fn drives_query(drives: &[char], q: &str) -> Option<String> {
    let terms = terms(q)?;
    if drives.len() == 1 { Some(format!("{}: {terms}", drives[0])) } else { Some(terms) }
}

/// Whether `path` is inside `dir` (case-insensitive, whole path components).
fn under(dir: &str, path: &str) -> bool {
    let d = dir.trim_end_matches(['\\', '/']).to_lowercase();
    let p = path.to_lowercase();
    if d.is_empty() { return false; }
    p.len() > d.len() && p.starts_with(&d) && (d.ends_with(':') || p.as_bytes().get(d.len()) == Some(&b'\\'))
}

fn on_drive(d: char, path: &str) -> bool {
    drive_of(Path::new(path)).is_some_and(|x| x == d.to_ascii_uppercase())
}

/// Builds rows from Everything results, dropping stale, excluded and non-matching names.
fn rows_from_everything(results: crate::everything::Results, q: &str, max: usize, keep: impl Fn(&str) -> bool) -> (Vec<Row>, bool) {
    let total = results.total;
    let rules = search::excludes();
    let mut matches = matcher(q);
    let mut rows = Vec::new();
    for (path, _) in results.items {
        let Some(p) = path.to_str() else { continue };
        if in_recycle_bin(p) || search::hidden(&rules, p) || !keep(p) { continue; }
        let name = p.rsplit('\\').next().unwrap_or(p);
        if !matches(name) { continue; }
        if let Some(r) = hit(p) { rows.push(r); }
    }
    rows.sort_by_cached_key(|r| (r.name.matches('\\').count(), r.name.to_lowercase()));
    let cut = rows.len() >= max || total > max as u32;
    (rows, cut)
}

/// Finds names below a folder through Everything. None = no Everything SDK or live index.
pub(super) fn everything_folder(dir: &Path, q: &str, max: usize) -> Option<(Vec<Row>, bool)> {
    let query = folder_query(dir, q)?;
    let results = crate::everything::query(&query, max as u32, false, 1)?;
    let shown = dir.to_str()?.replace('/', "\\");
    Some(rows_from_everything(results, q, max, |p| under(&shown, p)))
}

/// Finds names on a drive or all drives through Everything. None = no Everything SDK or live index.
pub(super) fn everything_drives(drives: &[char], q: &str, max: usize) -> Option<Hits> {
    let query = drives_query(drives, q)?;
    let results = crate::everything::query(&query, max as u32, false, 1)?;
    let single = (drives.len() == 1).then(|| drives[0].to_ascii_uppercase());
    let (rows, _) = rows_from_everything(results, q, max, |p| single.is_none_or(|d| on_drive(d, p)));
    Some(Hits { rows, more: String::new() })
}

/// Asks the services of `drives`; None = there is none.
pub(super) fn query_pipes(drives: &[char], q: &str) -> Option<Hits> {
    if crate::everything::enabled() {
        if let Some(hits) = everything_drives(drives, q, 2000) {
            return Some(hits);
        }
    }
    let mut hits = Hits { rows: vec![], more: String::new() };
    let mut indexed = false;
    // Ask the service to drop the Recycle Bin itself (one exclusion line after the query, common/src/search.rs `request`),
    // so deleted files cannot fill its 100-row cut. A service from before exclusions returns nothing for such a request:
    // ask the plain query then and filter here.
    let request = format!("{q}\n\\$Recycle.Bin");
    for &d in drives {
        let ask = |q: &str| search::ask(d, q).and_then(Result::ok);
        let reply = match ask(&request) {
            Some(r) if !r.trim().is_empty() => r,
            Some(_) => match ask(q) { Some(r) => r, None => continue },
            None => continue,
        };
        indexed = true;
        for line in reply.lines() {
            if line.starts_with("... ") { hits.more = format!(", {}", line.trim_start_matches("... ")); continue; }
            if in_recycle_bin(line) { continue; }
            let m = fs::metadata(line).ok();
            hits.rows.push(row(line.to_string(), m.as_ref()));
        }
    }
    indexed.then_some(hits)
}

/// The longest piece of `q` without wildcards: every name that matches `q` has it.
fn literal(q: &str) -> &str { q.split(['*', '?']).max_by_key(|p| p.len()).unwrap_or("") }

/// What the index knows below `dir`, long before a walk gets there: hands over at most `max_hits` rows and returns their paths in
/// lowercase, and the result `walk_local_search` would have if no walk is needed. It is when there is no service or an older one,
/// which has a file with several names (hard links) under one of them only.
pub(super) fn search_folder(dir: &Path, q: &str, max_hits: usize, cancelled: impl Fn() -> bool, mut on_batch: impl FnMut(Vec<Row>)) -> (HashSet<String>, Option<(Vec<Row>, bool, bool)>) {
    let mut given = HashSet::new();
    let q = q.to_lowercase();
    let (mut grouped, all) = matches_in(dir, &q).unwrap_or_default();
    let mut pos = 0;
    while pos < grouped.len() && given.len() < max_hits {
        if cancelled() { return (given, Some((vec![], false, false))); }
        let depth = grouped[pos].0;
        let end = grouped[pos..].partition_point(|(d, _)| *d == depth) + pos;
        // Sort only the depth level being consumed so deep buckets are never lowercased once `max_hits` is full.
        grouped[pos..end].sort_by_cached_key(|(_, p)| p.to_lowercase());
        for some in grouped[pos..end].chunks(64) {
            if cancelled() { return (given, Some((vec![], false, false))); }
            if given.len() == max_hits { break; }
            // what is gone or may not be read is no hit: the service sees more than the user
            let rows: Vec<Row> = some.iter().filter_map(|(_, p)| hit(p)).take(max_hits - given.len()).collect();
            given.extend(rows.iter().map(|r| r.name.to_lowercase()));
            if !rows.is_empty() { on_batch(rows); }
        }
        pos = end;
    }
    let cut = given.len() == max_hits;
    let end = if cut || (all && !given.is_empty()) { Some((vec![], cut, false)) } else if all { other_layout(dir, &q, max_hits) } else { None };
    (given, end)
}

/// Nothing is named `q`: the hits of the same keys in the other keyboard layout. None: the index cannot tell.
fn other_layout(dir: &Path, q: &str, max_hits: usize) -> Option<(Vec<Row>, bool, bool)> {
    let other = flip_layout(q);
    if has_wildcards(q) || other == q { return Some((vec![], false, false)); }
    let (mut grouped, true) = matches_in(dir, &other)? else { return None };
    let (mut rows, mut pos) = (Vec::new(), 0);
    while pos < grouped.len() && rows.len() < max_hits {
        let depth = grouped[pos].0;
        let end = grouped[pos..].partition_point(|(d, _)| *d == depth) + pos;
        grouped[pos..end].sort_by_cached_key(|(_, p)| p.to_lowercase());
        rows.extend(grouped[pos..end].iter().filter_map(|(_, p)| hit(p)).take(max_hits - rows.len()));
        pos = end;
    }
    let (cut, flipped) = (rows.len() == max_hits, !rows.is_empty());
    Some((rows, cut, flipped))
}

fn group_by_depth(paths: Vec<String>) -> Vec<(usize, String)> {
    let mut keyed: Vec<(usize, String)> = paths.into_iter().map(|p| (p.matches('\\').count(), p)).collect();
    keyed.sort_unstable_by_key(|(d, _)| *d);
    keyed
}

/// Paths below `dir` whose name matches `q`, grouped by depth (nearest first), and whether these are all.
/// None: the index cannot tell.
fn matches_in(dir: &Path, q: &str) -> Option<(Vec<(usize, String)>, bool)> {
    drive_of(dir)?;
    let shown = dir.to_str()?;
    // the index has every file under its real path only: not below a link, a short name or a drive made by subst
    if !same_path(fs::canonicalize(dir).ok()?.to_str()?.strip_prefix(r"\\?\")?, shown) { return None; }
    let (mut paths, all) = search::names_in(shown, literal(q))?;
    let mut matches = matcher(q);
    paths.retain(|p| !in_recycle_bin(p) && p.rsplit('\\').next().is_some_and(&mut matches));
    Some((group_by_depth(paths), all))
}

fn hit(path: &str) -> Option<Row> {
    let m = fs::symlink_metadata(path).ok()?; // of a link itself, as a walk sees it
    let mut r = row(path.to_string(), Some(&m));
    r.dir = m.file_attributes() & 0x10 != 0; // FILE_ATTRIBUTE_DIRECTORY
    if r.dir { r.size = SIZE_UNKNOWN; }
    Some(r)
}

#[cfg(test)]
#[test]
fn everything_queries_scope_by_folder_and_drive() {
    assert_eq!(folder_query(Path::new(r"C:\Users\Me"), "my report").as_deref(), Some(r"C:\Users\Me\ my report"));
    assert_eq!(folder_query(Path::new(r"C:\Users\My Files"), "report").as_deref(), Some(r#""C:\Users\My Files\" report"#));
    assert_eq!(folder_query(Path::new(r"C:\"), "report").as_deref(), Some(r"C:\ report"));
    assert_eq!(folder_query(Path::new(r"\\nas\share"), "report"), None);
    assert_eq!(folder_query(Path::new(r"\\?\C:\Users\Me"), "report"), None);
    assert_eq!(folder_query(Path::new(r"C:\Users\Me"), "   "), None);
    assert_eq!(drives_query(&['D'], "report").as_deref(), Some("D: report"));
    assert_eq!(drives_query(&['A', 'B'], "report").as_deref(), Some("report"));
    assert!(under(r"C:\foo", r"C:\foo\bar.txt"));
    assert!(under(r"C:\", r"C:\foo.txt"));
    assert!(!under(r"C:\foo", r"C:\foobar\x.txt"));
    assert!(!under(r"C:\foo", r"C:\foo"));
    assert!(!under(r"C:\foo", r"D:\foo\x.txt"));
}

#[cfg(test)]
#[test]
fn every_match_has_the_literal_part() {
    assert_eq!(literal("my report"), "my report");
    assert_eq!(literal("*.jpeg"), ".jpeg");
    assert_eq!(literal("a*report?.txt"), "report");
    assert_eq!(literal("*"), "");
    assert!(matcher("*.txt")("A.TXT") && !matcher("*.txt")("a.txt.bak"));
    assert!(matcher("y r")("My Report") && !matcher("y r")("myreport"));
}

#[cfg(test)]
#[test]
fn depth_grouping_orders_nearest_first_without_dropping_deep_hits() {
    let paths = vec![
        r"C:\a\b\c\deep.txt".to_string(),
        r"C:\a\near.txt".to_string(),
        r"C:\a\b\mid.txt".to_string(),
    ];
    let grouped = group_by_depth(paths);
    let depths: Vec<usize> = grouped.iter().map(|(d, _)| *d).collect();
    assert_eq!(depths, vec![2, 3, 4]);
    assert_eq!(grouped[0].1, r"C:\a\near.txt");
    assert_eq!(grouped[2].1, r"C:\a\b\c\deep.txt");
}
