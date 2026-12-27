//! The search of a volume on a real ext4 image (made on the spot; skipped
//! when e2fsprogs is not installed): names, paths, regular expressions,
//! contents (also across a block edge) and stopping.

#![cfg(unix)]

use crate::tools::{ext4_image, have};

use rawfscore::App;
use rawfscore::app::{Hit, search_volume};
use rawfscore::search::{Matcher, Query};

fn find(app: &App, term: &str, regex: bool, content: bool) -> (Vec<Hit>, Vec<(u64, u64)>) {
    let m = Matcher::new(&Query { term: term.into(), regex, content }).expect("term");
    let vol = app.session.opened.clone().expect("opened");
    let (mut hits, mut steps) = (Vec::new(), Vec::new());
    let end = search_volume(&vol, false, "/", &m, &|| false, &mut |h| hits.push(h), &mut |d, t| steps.push((d, t)))
        .expect("search");
    assert!(!end.truncated);
    hits.sort_by(|a, b| a.path.cmp(&b.path));
    (hits, steps)
}

fn paths(h: &[Hit]) -> Vec<&str> {
    h.iter().map(|h| h.path.as_str()).collect()
}

#[test]
fn a_real_volume_is_searched_by_name_path_and_content() {
    if !have("mkfs.ext4") {
        return;
    }
    let base = std::env::temp_dir().join(format!("rawfs-search-{}", std::process::id()));
    let tree = base.join("tree");
    std::fs::create_dir_all(tree.join("fotos/2023")).expect("tree");
    std::fs::create_dir_all(tree.join("docs")).expect("tree");
    std::fs::write(tree.join("fotos/2023/Beach.JPG"), b"jpeg").expect("file");
    std::fs::write(tree.join("fotos/old.jpg"), b"jpeg").expect("file");
    std::fs::write(tree.join("docs/notes.txt"), b"the Secret word is here").expect("file");
    // A needle that crosses the 1 MiB block edge of the reads.
    let mut big = vec![b'.'; (1 << 20) - 4];
    big.extend_from_slice(b"HAYSTACK-NEEDLE");
    big.extend(vec![b'.'; 5000]);
    std::fs::write(tree.join("docs/big.bin"), &big).expect("file");
    let image = base.join("search.img");
    ext4_image(&image, &tree, 48);

    let mut app = App::default();
    app.source_path = image.to_string_lossy().into_owned();
    app.open_source();

    let (h, steps) = find(&app, "*.jpg", false, false);
    assert_eq!(paths(&h), ["/fotos/2023/Beach.JPG", "/fotos/old.jpg"]);
    assert!(h.iter().all(|h| !h.is_dir && h.size == 4));
    let last = steps.last().expect("progress");
    assert_eq!(last.0, last.1, "ends complete");

    // Folders are hits too, and a term with a slash looks at the path.
    let (h, _) = find(&app, "2023", false, false);
    assert_eq!(paths(&h), ["/fotos/2023"]);
    assert!(h[0].is_dir);
    let (h, _) = find(&app, "fotos/2023/*", false, false);
    assert_eq!(paths(&h), ["/fotos/2023/Beach.JPG"]);
    let (h, _) = find(&app, r"^/docs/.*\.txt$", true, false);
    assert_eq!(paths(&h), ["/docs/notes.txt"]);

    // Contents.
    let (h, _) = find(&app, "secret*here", false, true);
    assert_eq!(paths(&h), ["/docs/notes.txt"]);
    let (h, _) = find(&app, "haystack-needle", false, true);
    assert_eq!(paths(&h), ["/docs/big.bin"]);
    let (h, _) = find(&app, "nothing like this", false, true);
    assert!(h.is_empty());

    // A stop request ends the walk before it finds anything.
    let m = Matcher::new(&Query { term: "*".into(), regex: false, content: false }).expect("term");
    let mut n = 0;
    let vol = app.session.opened.clone().expect("opened");
    search_volume(&vol, false, "/", &m, &|| true, &mut |_| n += 1, &mut |_, _| {}).expect("search");
    assert_eq!(n, 0);

    // reveal: the folder opens and the entry is selected.
    assert!(app.reveal("/fotos/2023/Beach.JPG").is_some());
    assert_eq!(app.view.cwd, ["fotos", "2023"]);
    assert_eq!(app.selected_name().as_deref(), Some("Beach.JPG"));
    let _ = std::fs::remove_dir_all(&base);
}
