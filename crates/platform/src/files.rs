//! Finding files through the index Windows already keeps. Nothing is indexed here.
use std::cmp::Reverse;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;
use windows::core::*;
use windows::Storage::Search::*;
use windows::Storage::*;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub name: String,
    pub path: String,
    pub folder: bool,
}

/// Files and folders under the user's profile whose name contains every word of `query`.
pub fn search(query: &str, max: usize) -> Result<Vec<Hit>> {
    let Some((home, names)) = home().zip(names(query)) else { return Ok(vec![]) };
    find(&home, &names, max)
}

/// The path that was typed or pasted, also with the quotation marks of "Copy as path" and with `%APPDATA%`.
/// Whether it is there is not asked.
pub fn typed_path(query: &str) -> Option<String> {
    let q = query.trim().trim_matches('"').trim();
    let q = if q.starts_with('%') { crate::util::expand(q) } else { q.replace('/', "\\") };
    let b = q.as_bytes();
    let there = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' || q.strip_prefix(r"\\").is_some_and(|r| r.split('\\').filter(|p| !p.is_empty()).count() >= 2);
    there.then_some(q)
}
/// What is at such a path, then what is in that folder. Of a path that is not complete: what it can become.
pub fn at(path: &str, max: usize) -> Vec<Hit> {
    let p = Path::new(path);
    let hit = |p: &Path, folder| Hit { name: p.file_name().unwrap_or(p.as_os_str()).to_string_lossy().into_owned(), path: p.to_string_lossy().into_owned(), folder };
    let here = std::fs::metadata(p).ok();
    let mut out: Vec<Hit> = here.iter().map(|m| hit(p, m.is_dir())).collect();
    let (dir, start) = match (&here, p.parent()) {
        (Some(m), _) if m.is_dir() => (p, String::new()),
        (None, Some(dir)) => (dir, p.file_name().unwrap_or_default().to_string_lossy().to_lowercase()),
        _ => return out,
    };
    let mut inside: Vec<Hit> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter(|e| e.file_name().to_string_lossy().to_lowercase().starts_with(&start) && e.metadata().is_ok_and(|m| m.file_attributes() & 2 == 0))
        .map(|e| hit(&e.path(), e.path().is_dir()))
        .collect();
    inside.sort_by_key(|h| (!h.folder, h.name.to_lowercase()));
    out.extend(inside);
    out.truncate(max);
    out
}

/// The names under the profile are kept in a file, not in memory: a search reads it line by line.
fn list_file() -> PathBuf {
    crate::util::data_dir().join("files.idx")
}
static READING: AtomicBool = AtomicBool::new(false);

/// What programs make for themselves and nobody looks for by name.
fn junk(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| ["o", "obj", "rmeta", "rlib", "pdb", "ilk", "pyc", "tmp"].iter().any(|j| e.eq_ignore_ascii_case(j)))
}

/// Read the names again, in the background, if the file is older than ten minutes.
pub fn warm() {
    let age = std::fs::metadata(list_file()).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.is_some_and(|a| a < Duration::from_secs(600)) || READING.swap(true, SeqCst) {
        return;
    }
    crate::util::thread("file names", || {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
        if let Some(h) = home() {
            let (to, part) = (list_file(), list_file().with_extension("part"));
            let written = std::fs::File::create(&part).and_then(|f| {
                let mut w = BufWriter::new(f);
                walk(Path::new(&h), &mut w)?;
                w.flush()
            });
            if written.is_ok() {
                let _ = std::fs::rename(&part, &to);
            }
        }
        READING.store(false, SeqCst);
    });
}
/// A line that begins with `>` names a folder; those after it are what is in it.
fn walk(root: &Path, out: &mut impl Write) -> std::io::Result<()> {
    // Hidden and system.
    const SKIP: u32 = 0x2 | 0x4;
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        // Folders that say they only hold what can be made again, such as `target` of Rust.
        if dir.join("CACHEDIR.TAG").is_file() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        writeln!(out, ">{}", dir.display())?;
        for e in entries.flatten() {
            let Ok(m) = e.metadata() else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            if m.file_attributes() & SKIP != 0 || name.starts_with('.') || junk(&name) || ["AppData", "node_modules", "Start Menu", "__pycache__"].contains(&name.as_str()) {
                continue;
            }
            // Links are not followed, they can go round in circles.
            if m.is_dir() {
                dirs.push(e.path());
            }
            writeln!(out, "{}{}\t{name}", if m.is_dir() { 'd' } else { 'f' }, m.last_write_time() / 10_000_000)?;
        }
    }
    Ok(())
}
/// How well a name answers: the whole of it, its beginning, the beginnings of its words, or somewhere inside.
fn rank(name: &str, query: &str, words: &[String]) -> u8 {
    let stem = name.rsplit_once('.').map_or(name, |n| n.0);
    if name == query || stem == query {
        0
    } else if name.starts_with(query) {
        1
    } else if words.iter().all(|w| name.match_indices(w.as_str()).any(|(i, _)| name[..i].chars().next_back().is_none_or(|c| !c.is_alphanumeric()))) {
        2
    } else {
        3
    }
}
fn pick(list: impl BufRead, query: &str, max: usize) -> Vec<Hit> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return vec![];
    }
    let query = words.join(" ");
    let (mut list, mut line, mut lower, mut dir) = (list, String::new(), String::new(), String::new());
    let mut found: Vec<((u8, Reverse<u64>), Hit)> = vec![];
    loop {
        line.clear();
        if !list.read_line(&mut line).is_ok_and(|n| n > 0) {
            break;
        }
        let l = line.trim_end();
        if let Some(d) = l.strip_prefix('>') {
            dir.clear();
            dir.push_str(d);
            continue;
        }
        let Some((head, name)) = l.split_once('\t') else { continue };
        lower.clear();
        lower.extend(name.chars().flat_map(char::to_lowercase));
        if !words.iter().all(|w| lower.contains(w)) {
            continue;
        }
        let key = (rank(&lower, &query, &words), Reverse(head.get(1..).and_then(|t| t.parse().ok()).unwrap_or(0)));
        if found.len() < max || found.last().is_some_and(|f| key < f.0) {
            let at = found.partition_point(|f| f.0 <= key);
            found.insert(at, (key, Hit { name: name.into(), path: format!("{dir}\\{name}"), folder: head.starts_with('d') }));
            found.truncate(max);
        }
    }
    found.into_iter().map(|f| f.1).collect()
}
/// The same question as `search`, answered from the file of names. Empty until there is one.
pub fn quick(query: &str, max: usize) -> Vec<Hit> {
    warm();
    std::fs::File::open(list_file()).map(|f| pick(BufReader::with_capacity(64 << 10, f), query, max)).unwrap_or_default()
}

/// Filters by the words typed: every word in the file name, without Everything's own syntax characters.
fn search_words(query: &str) -> Vec<String> {
    query.split_whitespace().filter_map(|w| {
        let w = w.replace(['"', '*', '(', ')', ':'], "");
        (!w.is_empty()).then_some(w)
    }).collect()
}

/// Ranks the paths Everything returned for `words`, dropping system/junk paths the same way `find` does.
fn rank_everything(paths: Vec<PathBuf>, words: &[String], max: usize) -> Vec<Hit> {
    let lower_words: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    if lower_words.is_empty() { return vec![]; }
    let joined = lower_words.join(" ");
    let rules = winrust_common::search::excludes();
    let mut found: Vec<((u8, usize, String), Hit)> = vec![];
    for path in paths {
        let Some(p) = path.to_str() else { continue };
        let name = p.rsplit('\\').next().unwrap_or(p);
        let lower = name.to_lowercase();
        if !lower_words.iter().all(|w| lower.contains(w)) { continue; }
        if junk(name) || p.contains(r"\target\") || OF_NO_USE.iter().any(|part| p.contains(part)) || p.to_lowercase().contains(r"\$recycle.bin\") {
            continue;
        }
        if winrust_common::search::hidden(&rules, p) { continue; }
        let folder = std::fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false);
        let key = (rank(&lower, &joined, &lower_words), lower.len(), lower);
        found.push((key, Hit { name: name.into(), path: p.into(), folder }));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().map(|f| f.1).take(max).collect()
}

/// Searches all drives the Everything index knows, when the option is on and Everything is reachable.
/// None = no Everything SDK or live Everything (the caller falls back to the Windows index).
pub fn everything(query: &str, max: usize) -> Option<Vec<Hit>> {
    let words = search_words(query);
    if words.is_empty() { return None; }
    let ask = words.join(" ");
    let cap = (max.max(64) * 4).min(512) as u32;
    let results = winrust_common::everything::search(&ask, cap)?;
    let paths = results.items.into_iter().map(|(p, _)| p).collect();
    Some(rank_everything(paths, &words, max))
}

/// The same everywhere else, for those who let Windows index more than their own folders. A disk it does not index has
/// nothing to say, and says so at once.
pub fn elsewhere(query: &str, max: usize) -> Vec<Hit> {
    let Some((home, names)) = home().zip(names(query)) else { return vec![] };
    let filter = format!("{names} AND NOT System.ItemPathDisplay:~<\"{home}\\\"");
    let mut out = vec![];
    for disk in crate::stats::fixed() {
        if out.len() < max {
            out.extend(find(&format!("{disk}:\\"), &filter, max - out.len()).unwrap_or_default());
        }
    }
    out
}

/// What programs keep for themselves, and shortcuts to apps, which are found as apps.
const OF_NO_USE: [&str; 2] = [r"\AppData\", r"\Start Menu\"];

fn home() -> Option<String> {
    std::env::var("USERPROFILE").ok().filter(|h| !h.is_empty())
}
/// The question to the index: every word somewhere in the name.
fn names(query: &str) -> Option<String> {
    let words: Vec<String> = query.split_whitespace().map(|w| w.replace(['"', '*', '(', ')', ':'], "")).filter(|w| !w.is_empty()).collect();
    (!words.is_empty()).then(|| words.iter().map(|w| format!("System.FileName:~=\"{w}\"")).collect::<Vec<_>>().join(" AND "))
}
fn find(dir: &str, filter: &str, max: usize) -> Result<Vec<Hit>> {
    let o = QueryOptions::new()?;
    o.SetFolderDepth(FolderDepth::Deep)?;
    o.SetIndexerOption(IndexerOption::OnlyUseIndexer)?;
    o.SetUserSearchFilter(&HSTRING::from(filter))?;
    let sort = o.SortOrder()?;
    sort.Clear()?;
    sort.Append(&SortEntry { PropertyName: h!("System.DateModified").clone(), AscendingOrder: false })?;
    let dir = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(dir))?.join()?;
    let items = dir.CreateItemQueryWithOptions(&o)?.GetItemsAsync(0, max as u32)?.join()?;
    Ok(items
        .into_iter()
        .filter_map(|i| Some(Hit { name: i.Name().ok()?.to_string(), path: i.Path().ok()?.to_string(), folder: i.IsOfType(StorageItemTypes::Folder).unwrap_or(false) }))
        .filter(|h| !junk(&h.name) && !h.path.contains(r"\target\") && !h.path.is_empty() && !OF_NO_USE.iter().any(|p| h.path.contains(p)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_path_is_a_path() {
        let t = |q: &str| typed_path(q);
        assert_eq!(t(r#" "C:\My files\a - b.mp4" "#).as_deref(), Some(r"C:\My files\a - b.mp4"));
        assert_eq!(t("d:/x y").as_deref(), Some(r"d:\x y"));
        assert_eq!(t(r"\\nas\films new").as_deref(), Some(r"\\nas\films new"));
        assert!(t(r"%windir%\system32").is_some_and(|p| p.to_lowercase().ends_with(r":\windows\system32")));
        for no in ["c:", "note: this", "https://a.b/c d", r"\\nas", "50% off", "a/b c"] {
            assert_eq!(t(no), None, "{no}");
        }
    }
    #[test]
    fn a_path_with_spaces_leads_to_its_file() {
        let dir = std::env::temp_dir().join(format!("smooth path {}", std::process::id()));
        std::fs::create_dir_all(dir.join("Sub folder")).unwrap();
        std::fs::write(dir.join("Green Meadow - promo.mp4"), "").unwrap();
        let names = |p: PathBuf| at(&p.to_string_lossy(), 8).into_iter().map(|h| h.name).collect::<Vec<_>>();
        assert_eq!(names(dir.join("Green Meadow - promo.mp4")), ["Green Meadow - promo.mp4"]);
        assert_eq!(names(dir.join("green mead")), ["Green Meadow - promo.mp4"]);
        assert_eq!(names(dir.clone())[1..], ["Sub folder", "Green Meadow - promo.mp4"]);
        assert!(names(dir.join("nothing here")).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn everything_words_are_cleaned_and_ranked() {
        assert_eq!(search_words(r#" "my report" *.pdf "#), ["my", "report", ".pdf"]);
        let paths: Vec<PathBuf> = ["my report.txt", "report.pdf", "report-old.tmp", "other.txt"].iter().map(|f| PathBuf::from(r"C:\TestData").join(f)).collect();
        let got = rank_everything(paths, &["report".into()], 8);
        assert_eq!(got.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), ["report.pdf", "my report.txt"]);
        assert!(got.iter().all(|h| !h.folder));
    }
    #[test]
    #[ignore = "requires live Everything index"]
    fn live_everything_finds_a_new_file() {
        let name = format!("smooth-everything-live-{}.txt", std::process::id());
        // Not under AppData or a folder named `target`: Start search leaves those out, as the old index did.
        let dir = std::env::var_os("PUBLIC").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let file = dir.join(&name);
        std::fs::write(&file, b"x").unwrap();
        let mut found = false;
        for _ in 0..30 {
            if everything(&name, 8).is_some_and(|hits| hits.iter().any(|h| h.name == name)) { found = true; break; }
            std::thread::sleep(Duration::from_millis(300));
        }
        let _ = std::fs::remove_file(&file);
        assert!(found);
    }
    #[test]
    fn the_name_itself_comes_first() {
        let list = ">C:\\a\nf30\t7fri4oz.bin\nf20\tmy 4oz take.wav\nf10\t4oz.wav\n>C:\\b\nf40\tnotes.txt\n";
        let found: Vec<_> = pick(list.as_bytes(), "4OZ", 8).into_iter().map(|h| h.path).collect();
        assert_eq!(found, ["C:\\a\\4oz.wav", "C:\\a\\my 4oz take.wav", "C:\\a\\7fri4oz.bin"]);
        assert!(junk("x4oz.o") && !junk("4oz.wav"));
    }
}
