use rawblow_core::lightroom::*;
use rawblow_core::transfer::{
    self, Action, Companions, ConflictPolicy, Numbering, RenameRule, TransferRequest, TransferSplit,
};
use rawblow_core::{Entry, Label};
use std::{fs, path::Path};

fn entry(path: &str, label: Label, stars: u8) -> LrJobEntry {
    LrJobEntry {
        path: path.into(),
        label,
        stars,
    }
}

#[test]
fn plugin_records_preserve_paths_flags_and_ratings() {
    let entries = [
        entry(r"C:\My Photos\여행 2026\1.NEF", Label::Pick, 3),
        entry("/Users/me/2.ARW", Label::Reject, 0),
        entry("/tmp/a=b/IMG=99.CR3", Label::Hold, 9),
        entry("/tmp/4.jpg", Label::Unrated, 2),
    ];
    assert_eq!(
        format_job(&entries).unwrap(),
        concat!(
            "rawblow-lr 1\n",
            "flag=1 rating=3 path=C:\\My Photos\\여행 2026\\1.NEF\n",
            "flag=-1 rating=0 path=/Users/me/2.ARW\n",
            "flag=0 rating=5 path=/tmp/a=b/IMG=99.CR3\n",
            "flag=0 rating=2 path=/tmp/4.jpg\n",
        )
    );
    for path in ["", "bad\nname", "bad\rname"] {
        assert!(format_job(&[entry(path, Label::Pick, 0)]).is_err());
    }
}

#[cfg(unix)]
#[test]
fn invalid_utf8_is_rejected() {
    use std::os::unix::ffi::OsStrExt;
    let path = Path::new(std::ffi::OsStr::from_bytes(b"/bad\xff"));
    let e = LrJobEntry {
        path: path.into(),
        label: Label::Hold,
        stars: 0,
    };
    assert!(format_job(&[e]).is_err());
    assert!(bridge_url(path).is_err());
}

#[test]
fn jobs_are_published_in_order_in_a_new_queue() {
    let tmp = tempfile::tempdir().unwrap();
    let queue = tmp.path().join("queue");
    assert_eq!(
        write_job_in(&queue, &[]).unwrap_err(),
        "no photos to send to Lightroom"
    );
    assert!(!queue.exists());
    let entries = [entry("a.jpg", Label::Hold, 2)];
    let first = write_job_in(&queue, &entries).unwrap();
    let second = write_job_in(&queue, &entries).unwrap();
    assert!(first < second);
    let mut files: Vec<_> = queue
        .read_dir()
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    assert_eq!(files, [first, second]);
    for path in files {
        assert_eq!(path.extension().unwrap(), "rblr");
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "rawblow-lr 1\nflag=0 rating=2 path=a.jpg\n"
        );
    }
}

fn lua_urldecode(query: &str) -> String {
    let mut bytes = query.bytes();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'+' => b' ',
            b'%' => {
                let high = char::from(bytes.next().unwrap()).to_digit(16).unwrap();
                let low = char::from(bytes.next().unwrap()).to_digit(16).unwrap();
                (high * 16 + low) as u8
            }
            b => b,
        });
    }
    String::from_utf8(decoded).unwrap()
}

#[test]
fn query_survives_plugin_url_handler() {
    let path = r"C:\한글 日本+a%&#?=._-~.rblr";
    assert_eq!(
        percent_encode_query_value(path),
        "C%3A%5C%ED%95%9C%EA%B8%80%20%E6%97%A5%E6%9C%AC%2Ba%25%26%23%3F%3D._-~.rblr"
    );
    let url = bridge_url(Path::new(path)).unwrap();
    let value = url
        .strip_prefix("lightroom://net.rawblow.bridge?job=")
        .unwrap();
    assert_eq!(lua_urldecode(value), path);
}

#[cfg(windows)]
#[test]
fn windows_verbatim_paths_are_usable_by_lightroom() {
    for (verbatim, ordinary) in [
        (r"\\?\C:\Photos\1.NEF", r"C:\Photos\1.NEF"),
        (r"\\?\UNC\server\photos\1.NEF", r"\\server\photos\1.NEF"),
    ] {
        let planned = vec![
            (verbatim.into(), Label::Pick, 2),
            (ordinary.into(), Label::Reject, 0),
        ];
        assert_eq!(
            entries_from_planned(&planned),
            [entry(ordinary, Label::Pick, 2)]
        );
        assert_eq!(
            bridge_url(Path::new(verbatim)),
            bridge_url(Path::new(ordinary))
        );
    }
}

#[test]
fn planned_paths_are_resolved_and_deduplicated_in_order() {
    let relative = Path::new("Cargo.toml");
    let absolute = relative.canonicalize().unwrap();
    let planned = vec![
        (relative.into(), Label::Pick, 4),
        ("another.NEF".into(), Label::Hold, 0),
        (absolute, Label::Reject, 1),
    ];
    let entries = entries_from_planned(&planned);
    assert_eq!(entries.len(), 2);
    assert!(entries[0].path.is_absolute());
    assert_eq!((entries[0].label, entries[0].stars), (Label::Pick, 4));
    assert_eq!(entries[1], entry("another.NEF", Label::Hold, 0));
}

#[test]
fn copy_and_move_jobs_use_resolved_destination_paths() {
    for action in [Action::Copy, Action::Move] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        fs::create_dir(&dest).unwrap();
        let src = tmp.path().join("원본.NEF");
        fs::write(&src, b"photo").unwrap();
        fs::write(dest.join("001.NEF"), b"existing").unwrap();
        let mut e = Entry::from_members("원본".into(), vec![src.clone()]);
        e.label = Label::Reject;
        e.stars = 3;
        let req = TransferRequest {
            entries: &[e],
            dest: dest.clone(),
            action,
            labels: vec![Label::Reject],
            stars: vec![],
            tags: vec![],
            companions: Companions::Both,
            split: TransferSplit::None,
            conflict: ConflictPolicy::AutoIncrement,
            rename: Some(RenameRule {
                template: "{seq:03}".into(),
                numbering: Numbering::Order,
            }),
        };
        let report = transfer::execute(&req);
        assert_eq!(src.exists(), action == Action::Copy);
        let path = dest.join("001_001.NEF");
        assert_eq!(fs::read(&path).unwrap(), b"photo");
        let job = write_job_in(
            &tmp.path().join("queue"),
            &entries_from_planned(&report.outputs),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(job).unwrap(),
            format!("rawblow-lr 1\nflag=-1 rating=3 path={}\n", path.display())
        );
    }
}
