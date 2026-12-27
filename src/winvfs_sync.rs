//! winvfs_sync — what the Explorer view needs to write back into the volume,
//! with nothing from Windows in it so that it is tested on every platform:
//! where each name of the view comes from in the volume ([`PathMap`]), which
//! folders changed and have been quiet long enough to look at ([`Dirty`]), and
//! what has to be done to the volume to make it match a folder ([`plan`]).
//!
//! Windows does not say beforehand that a file is created or saved in the
//! folder, so the layer looks at a folder after the changes in it stop and
//! compares what is there with what the volume had. Comparing states, not
//! replaying events, makes it indifferent to the order and the number of
//! events, and a lost event only delays a change.

use crate::app::join_path;
use crate::winvfs_core::slashed;
use std::collections::{HashMap, HashSet};

/// How long a folder must stay without events before it is looked at: an
/// application that is still writing a file keeps producing them.
pub const QUIET_MS: u64 = 2000;

/// A time after every event: with it each folder counts as quiet.
const NOW_MAX: u64 = u64::MAX / 2;

/// A name of the view and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// The name as the view shows it.
    pub name: String,
    /// The path in the volume (what reads and changes address).
    pub src: String,
    pub is_dir: bool,
}

/// The key of a path in the view: relative to the view's root, with `/`,
/// without case (Windows folders do not tell `A` from `a`). The root is "".
pub fn key(rel: &str) -> String {
    slashed(rel).to_lowercase()
}

/// The folder part and the name of a path relative to the root.
pub fn split(rel: &str) -> (String, String) {
    let t = slashed(rel);
    match t.rfind('/') {
        Some(i) => (t[..i].to_string(), t[i + 1..].to_string()),
        None => (String::new(), t.to_string()),
    }
}

/// How deep a path is (the root is 0).
fn depth(key: &str) -> usize {
    if key.is_empty() { 0 } else { key.matches('/').count() + 1 }
}

/// Where each name of the view comes from in the volume. A folder is known
/// once its listing was handed over to Windows, so everything in the map
/// exists in the folder (or was deleted from it since).
#[derive(Debug, Default)]
pub struct PathMap {
    /// Folder key -> child key -> child.
    dirs: HashMap<String, HashMap<String, Node>>,
}

impl PathMap {
    /// Adds the entries of a folder to what is known of it.
    pub fn extend(&mut self, dir_rel: &str, entries: impl IntoIterator<Item = Node>) {
        let dir = self.dirs.entry(key(dir_rel)).or_default();
        for n in entries {
            dir.insert(key(&n.name), n);
        }
    }

    /// Adds one entry.
    pub fn add(&mut self, dir_rel: &str, node: Node) {
        self.extend(dir_rel, [node]);
    }

    /// Whether the listing of the folder was handed over.
    #[cfg(test)]
    fn knows_dir(&self, dir_rel: &str) -> bool {
        self.dirs.contains_key(&key(dir_rel))
    }

    /// The entry at `rel`.
    pub fn get(&self, rel: &str) -> Option<&Node> {
        let (dir, name) = split(rel);
        self.dirs.get(&key(&dir))?.get(&key(&name))
    }

    /// The entries of a folder.
    pub fn children(&self, dir_rel: &str) -> Option<&HashMap<String, Node>> {
        self.dirs.get(&key(dir_rel))
    }

    /// The path in the volume of the folder `dir_rel` (the root is "/").
    pub fn dir_src(&self, dir_rel: &str) -> Option<String> {
        if key(dir_rel).is_empty() {
            return Some("/".into());
        }
        self.get(dir_rel).filter(|n| n.is_dir).map(|n| n.src.clone())
    }

    /// The path in the volume a new entry at `rel` would have.
    pub fn src_for_new(&self, rel: &str) -> Option<String> {
        let (dir, name) = split(rel);
        Some(join_path(&self.dir_src(&dir)?, &name))
    }

    /// Forgets the entry at `rel` and, when it is a folder, everything below.
    pub fn remove(&mut self, rel: &str) -> Option<Node> {
        let (dir, name) = split(rel);
        let node = self.dirs.get_mut(&key(&dir))?.remove(&key(&name))?;
        if node.is_dir {
            let below = key(rel);
            let prefix = format!("{below}/");
            self.dirs.retain(|k, _| *k != below && !k.starts_with(&prefix));
        }
        Some(node)
    }

    /// Moves the entry at `from` to `to` (a new name, a new folder, or both),
    /// which is `to_src` in the volume; a folder takes what is below it along
    /// and the volume paths below it follow. False when `from` is unknown.
    pub fn rename(&mut self, from: &str, to: &str, to_src: &str) -> bool {
        let Some(node) = self.remove_keeping_below(from) else { return false };
        let (to_dir, to_name) = split(to);
        let old_src = node.src.clone();
        let moved = Node { name: to_name, src: to_src.to_string(), is_dir: node.is_dir };
        if node.is_dir {
            let (old, new) = (key(from), key(to));
            let old_prefix = format!("{old}/");
            let names: Vec<String> = self
                .dirs
                .keys()
                .filter(|k| **k == old || k.starts_with(&old_prefix))
                .cloned()
                .collect();
            for k in names {
                let Some(mut kids) = self.dirs.remove(&k) else { continue };
                for n in kids.values_mut() {
                    if let Some(rest) = n.src.strip_prefix(&old_src) {
                        n.src = format!("{to_src}{rest}");
                    }
                }
                self.dirs.insert(format!("{new}{}", &k[old.len()..]), kids);
            }
        }
        self.add(&to_dir, moved);
        true
    }

    /// Like `remove`, but a folder's own children stay in the map.
    fn remove_keeping_below(&mut self, rel: &str) -> Option<Node> {
        let (dir, name) = split(rel);
        self.dirs.get_mut(&key(&dir))?.remove(&key(&name))
    }

    /// What is below the folder at `rel` (not the folder itself), each with
    /// its path relative to the root, the deepest first: the order to delete
    /// a folder that is already gone from the view.
    pub fn below(&self, rel: &str) -> Vec<(String, Node)> {
        fn walk(map: &PathMap, rel: &str, out: &mut Vec<(String, Node)>) {
            let Some(kids) = map.children(rel) else { return };
            let mut kids: Vec<&Node> = kids.values().collect();
            kids.sort_by(|a, b| a.name.cmp(&b.name));
            let here = slashed(rel);
            for n in kids {
                let r = if here.is_empty() { n.name.clone() } else { format!("{here}/{}", n.name) };
                if n.is_dir {
                    walk(map, &r, out);
                }
                out.push((r, n.clone()));
            }
        }
        let mut out = Vec::new();
        walk(self, rel, &mut out);
        out
    }

    /// The folders known, as keys.
    pub fn dir_keys(&self) -> Vec<String> {
        self.dirs.keys().cloned().collect()
    }
}

/// The folders to look at: the ones where something happened, the time of the
/// last event, and the files that were written.
#[derive(Debug, Default)]
pub struct Dirty {
    /// Folder key -> (the folder relative to the root, time of the last event).
    dirs: HashMap<String, (String, u64)>,
    /// Keys of the files an event named.
    touched: HashSet<String>,
    /// Folder keys where events were lost.
    lost: HashSet<String>,
}

/// A folder that stayed quiet, with the files that were written in it.
#[derive(Debug, PartialEq, Eq)]
pub struct Quiet {
    pub rel: String,
    pub touched: HashSet<String>,
    /// Events of this folder were lost: any file in it may have changed.
    pub lost: bool,
}

impl Quiet {
    /// The keys of the files to take as written, given what the folder holds.
    pub fn written(&self, local: &[Local]) -> HashSet<String> {
        let mut out = self.touched.clone();
        if self.lost {
            let here = slashed(&self.rel);
            out.extend(local.iter().filter(|l| !l.is_dir).map(|l| {
                key(&if here.is_empty() { l.name.clone() } else { format!("{here}/{}", l.name) })
            }));
        }
        out
    }
}

impl Dirty {
    /// Something happened at `rel` (a file or a folder) at time `now` (ms).
    pub fn event(&mut self, rel: &str, now: u64) {
        let (dir, _) = split(rel);
        self.touched.insert(key(rel));
        self.mark(&dir, now);
    }

    /// The folder `dir_rel` has to be looked at.
    pub fn mark(&mut self, dir_rel: &str, now: u64) {
        self.dirs.insert(key(dir_rel), (slashed(dir_rel), now));
    }

    /// Everything may have changed (events were lost): every folder in
    /// `keys` is looked at.
    pub fn everything(&mut self, keys: impl IntoIterator<Item = String>, now: u64) {
        for k in keys.into_iter().chain([String::new()]) {
            self.mark(&k, now);
            self.lost.insert(key(&k));
        }
    }

    /// Takes the folders whose last event is `QUIET_MS` old or more, the
    /// shallower first (a folder is made before what is in it).
    pub fn take_quiet(&mut self, now: u64) -> Vec<Quiet> {
        let mut ready: Vec<String> = self
            .dirs
            .iter()
            .filter(|(_, (_, at))| now.saturating_sub(*at) >= QUIET_MS)
            .map(|(k, _)| k.clone())
            .collect();
        ready.sort_by_key(|k| (depth(k), k.clone()));
        ready
            .into_iter()
            .filter_map(|k| {
                let (rel, _) = self.dirs.remove(&k)?;
                let prefix = if k.is_empty() { String::new() } else { format!("{k}/") };
                let mine: HashSet<String> = self
                    .touched
                    .iter()
                    .filter(|t| t.strip_prefix(&prefix).is_some_and(|r| !r.contains('/')))
                    .cloned()
                    .collect();
                for t in &mine {
                    self.touched.remove(t);
                }
                Some(Quiet { rel, touched: mine, lost: self.lost.remove(&k) })
            })
            .collect()
    }

    /// Every folder at once, quiet or not: what is left when a view stops.
    pub fn take_all(&mut self) -> Vec<Quiet> {
        self.take_quiet(NOW_MAX)
    }

    /// Milliseconds until the next folder is quiet (`None` when nothing waits).
    pub fn wait(&self, now: u64) -> Option<u64> {
        self.dirs.values().map(|(_, at)| (at + QUIET_MS).saturating_sub(now)).min()
    }

    /// Whether nothing waits.
    pub fn is_empty(&self) -> bool {
        self.dirs.is_empty()
    }

    /// How many folders wait.
    pub fn len(&self) -> usize {
        self.dirs.len()
    }
}

/// What a name found in a folder is, as far as the planner cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An ordinary file or folder (made by the user, or not yet converted).
    Plain,
    /// A placeholder; `in_sync` is false once the user changed it.
    Placeholder { in_sync: bool },
}

/// A name found in a folder of the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Local {
    pub name: String,
    pub is_dir: bool,
    pub kind: Kind,
}

/// One thing to do to the volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// A new folder.
    Mkdir { rel: String, src: String },
    /// A new file, or a file whose content changed.
    Upload { rel: String, src: String },
    /// A name that is gone from the view.
    Delete { rel: String, src: String, is_dir: bool },
}

/// What makes the volume match the folder `dir_rel`: `local` is what the
/// folder holds, `touched` the keys of the files written there. Folders and
/// new files come first and deletions last, so that nothing is removed
/// before what replaces it is in place.
pub fn plan(dir_rel: &str, map: &PathMap, local: &[Local], touched: &HashSet<String>) -> Vec<Action> {
    let Some(known) = map.children(dir_rel) else { return Vec::new() };
    let Some(dir_src) = map.dir_src(dir_rel) else { return Vec::new() };
    let here = slashed(dir_rel);
    let rel_of = |name: &str| if here.is_empty() { name.to_string() } else { format!("{here}/{name}") };
    let (mut dirs, mut files, mut gone) = (Vec::new(), Vec::new(), Vec::new());
    for l in local {
        let node = known.get(&key(&l.name));
        let rel = rel_of(&l.name);
        match (l.is_dir, node) {
            (true, None) => dirs.push(Action::Mkdir { rel, src: join_path(&dir_src, &l.name) }),
            (false, None) => files.push(Action::Upload { rel, src: join_path(&dir_src, &l.name) }),
            (false, Some(n)) if !n.is_dir => {
                let changed = match l.kind {
                    Kind::Plain => touched.contains(&key(&rel)),
                    Kind::Placeholder { in_sync } => !in_sync,
                };
                if changed {
                    files.push(Action::Upload { rel, src: n.src.clone() });
                }
            }
            // A folder that is known stays; a file over a folder or the
            // opposite is left for the user to sort out.
            _ => {}
        }
    }
    let present: HashSet<String> = local.iter().map(|l| key(&l.name)).collect();
    for (k, n) in known {
        if !present.contains(k) {
            gone.push(Action::Delete { rel: rel_of(&n.name), src: n.src.clone(), is_dir: n.is_dir });
        }
    }
    // The same order every time; in a folder, files go before the folders
    // (what is below a folder is dealt with when the folder itself is gone).
    let rel_of_action = |a: &Action| match a {
        Action::Mkdir { rel, .. } | Action::Upload { rel, .. } | Action::Delete { rel, .. } => rel.clone(),
    };
    dirs.sort_by_key(rel_of_action);
    files.sort_by_key(rel_of_action);
    gone.sort_by_key(|a| (matches!(a, Action::Delete { is_dir: true, .. }), rel_of_action(a)));
    dirs.into_iter().chain(files).chain(gone).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, src: &str, is_dir: bool) -> Node {
        Node { name: name.into(), src: src.into(), is_dir }
    }

    fn map() -> PathMap {
        let mut m = PathMap::default();
        m.extend("", [node("docs", "/docs", true), node("a.txt", "/a.txt", false)]);
        m.extend("docs", [node("x.md", "/docs/x.md", false), node("sub", "/docs/sub", true)]);
        m.extend("docs/sub", [node("deep.bin", "/docs/sub/deep.bin", false)]);
        m
    }

    fn file(name: &str, kind: Kind) -> Local {
        Local { name: name.into(), is_dir: false, kind }
    }

    fn dir(name: &str) -> Local {
        Local { name: name.into(), is_dir: true, kind: Kind::Plain }
    }

    #[test]
    fn below_lists_the_deepest_first() {
        let m = map();
        let names: Vec<String> = m.below("docs").into_iter().map(|(r, _)| r).collect();
        assert_eq!(names, ["docs/sub/deep.bin", "docs/sub", "docs/x.md"]);
        assert!(m.below("a.txt").is_empty() && m.below("nope").is_empty());
    }

    #[test]
    fn keys_ignore_case_and_slashes() {
        assert_eq!(key("\\Docs\\Sub/"), "docs/sub");
        assert_eq!(key(""), "");
        assert_eq!(split("docs\\sub\\f.txt"), ("docs/sub".into(), "f.txt".into()));
        assert_eq!(split("f.txt"), (String::new(), "f.txt".into()));
    }

    #[test]
    fn lookups_and_new_paths() {
        let m = map();
        assert_eq!(m.get("DOCS/X.MD").map(|n| n.src.as_str()), Some("/docs/x.md"));
        assert_eq!(m.get("docs/none"), None);
        assert_eq!(m.dir_src("").as_deref(), Some("/"));
        assert_eq!(m.dir_src("Docs/Sub").as_deref(), Some("/docs/sub"));
        assert_eq!(m.dir_src("a.txt"), None, "a file is not a folder");
        assert_eq!(m.src_for_new("new.txt").as_deref(), Some("/new.txt"));
        assert_eq!(m.src_for_new("docs/sub/n.txt").as_deref(), Some("/docs/sub/n.txt"));
        assert_eq!(m.src_for_new("nowhere/n.txt"), None);
    }

    #[test]
    fn remove_takes_the_tree() {
        let mut m = map();
        assert!(m.remove("docs").is_some());
        assert!(!m.knows_dir("docs") && !m.knows_dir("docs/sub"));
        assert!(m.get("docs").is_none() && m.get("a.txt").is_some());
        assert!(m.remove("docs").is_none());
    }

    #[test]
    fn rename_moves_the_tree_and_its_volume_paths() {
        let mut m = map();
        assert!(m.rename("docs", "Papers", "/Papers"));
        assert!(m.get("docs").is_none());
        assert_eq!(m.get("papers").map(|n| n.src.as_str()), Some("/Papers"));
        assert_eq!(m.get("papers/x.md").map(|n| n.src.as_str()), Some("/Papers/x.md"));
        assert_eq!(m.get("papers/sub/deep.bin").map(|n| n.src.as_str()), Some("/Papers/sub/deep.bin"));
        assert!(!m.knows_dir("docs") && m.knows_dir("papers/sub"));
        // Into another folder, as a file.
        assert!(m.rename("a.txt", "papers/sub/b.txt", "/Papers/sub/b.txt"));
        assert!(m.get("a.txt").is_none());
        assert_eq!(m.get("papers/sub/b.txt").map(|n| n.name.as_str()), Some("b.txt"));
        assert!(!m.rename("ghost", "x", "/x"));
    }

    #[test]
    fn rename_does_not_touch_a_sibling_with_a_longer_name() {
        let mut m = map();
        m.extend("", [node("docs2", "/docs2", true)]);
        m.extend("docs2", [node("k", "/docs2/k", false)]);
        assert!(m.rename("docs", "d", "/d"));
        assert_eq!(m.get("docs2/k").map(|n| n.src.as_str()), Some("/docs2/k"));
    }

    #[test]
    fn dirty_waits_for_quiet_and_goes_shallow_first() {
        let mut d = Dirty::default();
        d.event("docs/sub/new.txt", 100);
        d.event("docs/new.txt", 150);
        d.event("top.txt", 200);
        assert_eq!(d.take_quiet(1000), Vec::new(), "still noisy");
        assert_eq!(d.wait(1000), Some(1100));
        let q = d.take_quiet(2150);
        let order: Vec<&str> = q.iter().map(|x| x.rel.as_str()).collect();
        assert_eq!(order, ["docs", "docs/sub"], "top is not quiet yet; shallow first");
        assert!(q[0].touched.contains("docs/new.txt") && !q[0].touched.contains("docs/sub/new.txt"));
        assert!(q[1].touched.contains("docs/sub/new.txt"));
        let rest = d.take_quiet(2300);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].rel, "");
        assert!(rest[0].touched.contains("top.txt"));
        assert!(d.is_empty() && d.wait(9999).is_none());
    }

    #[test]
    fn a_new_event_postpones_the_folder() {
        let mut d = Dirty::default();
        d.event("a.txt", 0);
        d.event("b.txt", 1500);
        assert!(d.take_quiet(2100).is_empty());
        assert_eq!(d.take_quiet(3500).len(), 1);
    }

    #[test]
    fn plan_uploads_new_and_written_files() {
        let m = map();
        let local = [
            file("x.md", Kind::Plain),
            file("fresh.txt", Kind::Plain),
            file("other.md", Kind::Plain),
            dir("sub"),
        ];
        let touched: HashSet<String> = ["docs/x.md".to_string()].into();
        let p = plan("docs", &m, &local, &touched);
        assert_eq!(
            p,
            vec![
                Action::Upload { rel: "docs/fresh.txt".into(), src: "/docs/fresh.txt".into() },
                Action::Upload { rel: "docs/other.md".into(), src: "/docs/other.md".into() },
                Action::Upload { rel: "docs/x.md".into(), src: "/docs/x.md".into() },
            ],
            "the known folder is kept, the written file goes up again"
        );
        // Without an event a plain file that is known is left alone.
        let p = plan("docs", &m, &local, &HashSet::new());
        assert!(!p.iter().any(|a| matches!(a, Action::Upload { rel, .. } if rel == "docs/x.md")));
    }

    #[test]
    fn plan_ignores_files_that_are_in_sync() {
        let m = map();
        let local = [
            file("x.md", Kind::Placeholder { in_sync: true }),
            dir("sub"),
        ];
        let touched: HashSet<String> = ["docs/x.md".to_string()].into();
        assert!(plan("docs", &m, &local, &touched).is_empty(), "events of our own conversions do nothing");
        let local = [file("x.md", Kind::Placeholder { in_sync: false }), dir("sub")];
        assert_eq!(
            plan("docs", &m, &local, &HashSet::new()),
            vec![Action::Upload { rel: "docs/x.md".into(), src: "/docs/x.md".into() }],
            "a changed placeholder goes up without any event"
        );
    }

    #[test]
    fn plan_makes_folders_first_and_deletes_last() {
        let m = map();
        let local = [dir("newdir"), file("n.txt", Kind::Plain)];
        let p = plan("docs", &m, &local, &HashSet::new());
        assert_eq!(p.len(), 4);
        assert_eq!(p[0], Action::Mkdir { rel: "docs/newdir".into(), src: "/docs/newdir".into() });
        assert_eq!(p[1], Action::Upload { rel: "docs/n.txt".into(), src: "/docs/n.txt".into() });
        // x.md and sub are not in the folder any more: files before folders.
        assert_eq!(p[2], Action::Delete { rel: "docs/x.md".into(), src: "/docs/x.md".into(), is_dir: false });
        assert_eq!(p[3], Action::Delete { rel: "docs/sub".into(), src: "/docs/sub".into(), is_dir: true });
    }

    #[test]
    fn plan_matches_names_without_case_and_keeps_the_volume_name() {
        let m = map();
        let local = [file("X.MD", Kind::Placeholder { in_sync: false }), dir("SUB")];
        let p = plan("docs", &m, &local, &HashSet::new());
        assert_eq!(p, vec![Action::Upload { rel: "docs/X.MD".into(), src: "/docs/x.md".into() }]);
    }

    #[test]
    fn plan_of_an_unknown_folder_does_nothing() {
        let m = map();
        assert!(plan("elsewhere", &m, &[file("a", Kind::Plain)], &HashSet::new()).is_empty());
    }

    #[test]
    fn plan_in_the_root() {
        let m = map();
        let local = [file("a.txt", Kind::Plain), dir("docs"), file("b.txt", Kind::Plain)];
        let p = plan("", &m, &local, &HashSet::new());
        assert_eq!(p, vec![Action::Upload { rel: "b.txt".into(), src: "/b.txt".into() }]);
    }
}
