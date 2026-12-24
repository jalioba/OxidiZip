use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use oxidizip::*;
use tempfile::TempDir;

fn tree(root: &Path) -> PathBuf {
    let src = root.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    for (name, body) in
        [("a b.txt", "hello"), ("-C", "c"), ("@x", "at"), ("тест [a]*", "u"), ("sub/f", "deep")]
    {
        fs::write(src.join(name), body).unwrap();
    }
    symlink("sub/f", src.join("inner")).unwrap();
    symlink("/etc/passwd", src.join("outer")).unwrap();
    src
}

fn children(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect()
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap()
}

fn open(path: &Path, password: Option<&str>) -> Result<Archive> {
    let opts = Options { password: password.map(Into::into), ..Options::default() };
    Archive::open(path, &opts, &Ctx::default())
}

fn extract(a: &Archive, sel: &[&str], dest: &Path, password: Option<&str>) -> Result<Vec<String>> {
    let opts = Options { password: password.map(Into::into), ..Options::default() };
    let sel: Vec<PathBuf> = sel.iter().map(Into::into).collect();
    a.extract(&sel, dest, Conflict::Overwrite, &opts, &Ctx::default())
}

fn check_tree(dest: &Path, warnings: &[String]) {
    assert_eq!(read(dest.join("a b.txt")), "hello");
    assert_eq!(read(dest.join("-C")), "c");
    assert_eq!(read(dest.join("@x")), "at");
    assert_eq!(read(dest.join("тест [a]*")), "u");
    assert_eq!(read(dest.join("sub/f")), "deep");
    assert_eq!(fs::read_link(dest.join("inner")).unwrap(), Path::new("sub/f"));
    assert!(fs::symlink_metadata(dest.join("outer")).is_err(), "absolute link survived");
    assert!(warnings.iter().any(|w| w.contains("outer")), "{warnings:?}");
    assert!(!children(dest).iter().any(|p| p.to_string_lossy().contains(".oxidizip-")));
}

#[test]
fn round_trip_every_format() {
    let tmp = TempDir::new().unwrap();
    let src = tree(tmp.path());
    for format in Format::ALL {
        let out = tmp.path().join(format!("out.{}", format.ext()));
        create(&children(&src), &out, format, None, &Ctx::default()).unwrap();
        let archive = open(&out, None).unwrap();
        let link = archive.entries.iter().find(|e| e.path == Path::new("outer")).unwrap();
        assert!(link.size < 100, "{format:?} followed the symlink");
        archive.test(&Options::default(), &Ctx::default()).unwrap();
        let dest = tmp.path().join(format!("x-{}", format.ext()));
        let warnings = extract(&archive, &[], &dest, None).unwrap();
        check_tree(&dest, &warnings);

        let one = tmp.path().join(format!("one-{}", format.ext()));
        extract(&archive, &["sub/f", "тест [a]*"], &one, None).unwrap();
        assert_eq!(read(one.join("f")), "deep", "{format:?}");
        assert_eq!(read(one.join("тест [a]*")), "u");
        assert_eq!(children(&one).len(), 2, "{format:?}");
    }
}

#[test]
fn passwords() {
    let tmp = TempDir::new().unwrap();
    let src = tree(tmp.path());
    for format in [Format::SevenZip, Format::Zip] {
        let out = tmp.path().join(format!("enc.{}", format.ext()));
        create(&children(&src), &out, format, Some("p w$'"), &Ctx::default()).unwrap();
        if format == Format::SevenZip {
            assert!(matches!(open(&out, None), Err(Error::NeedPassword)));
            assert!(matches!(open(&out, Some("bad")), Err(Error::WrongPassword)));
        }
        let archive = open(&out, Some("p w$'")).unwrap();
        assert!(archive.encrypted());
        let dest = tmp.path().join(format!("d-{}", format.ext()));
        assert!(matches!(extract(&archive, &[], &dest, None), Err(Error::NeedPassword)));
        assert!(matches!(extract(&archive, &[], &dest, Some("bad")), Err(Error::WrongPassword)));
        assert!(children(&dest).is_empty(), "leftovers: {:?}", children(&dest));
        let warnings = extract(&archive, &[], &dest, Some("p w$'")).unwrap();
        check_tree(&dest, &warnings);
    }
}

#[test]
fn add_and_delete_keep_encryption() {
    let tmp = TempDir::new().unwrap();
    let src = tree(tmp.path());
    let extra = tmp.path().join("extra.txt");
    fs::write(&extra, "more").unwrap();
    let opts = Options { password: Some("pw".into()), ..Options::default() };
    for format in [Format::SevenZip, Format::Zip] {
        let out = tmp.path().join(format!("m.{}", format.ext()));
        create(&children(&src), &out, format, Some("pw"), &Ctx::default()).unwrap();
        open(&out, Some("pw")).unwrap().add(std::slice::from_ref(&extra), &opts, &Ctx::default()).unwrap();
        let archive = open(&out, Some("pw")).unwrap();
        let added = archive.entries.iter().find(|e| e.path == Path::new("extra.txt")).unwrap();
        assert!(added.encrypted, "{format:?}: added file is not encrypted");
        assert_eq!(archive.hidden_names, format == Format::SevenZip);
        archive.delete(&["sub".into(), "тест [a]*".into()], &opts, &Ctx::default()).unwrap();
        let archive = open(&out, Some("pw")).unwrap();
        assert!(!archive.entries.iter().any(|e| e.path.starts_with("sub")));
        assert!(!archive.entries.iter().any(|e| e.path == Path::new("тест [a]*")));
        assert_eq!(archive.hidden_names, format == Format::SevenZip);
    }
}

fn sh(dir: &Path, script: &str) {
    let ok = Command::new("sh").args(["-ec", script]).current_dir(dir).status().unwrap();
    assert!(ok.success());
}

#[test]
fn hostile_archives_cannot_escape() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(
        root,
        "mkdir outside s1 s2 s2/d; ln -s \"$PWD/outside\" s1/d; echo pwn > s2/d/pwn
         tar -cf link.tar -C s1 d; tar -rf link.tar -C s2 d/pwn
         tar -cPf up.tar -C s2 --transform='s,^,../,' d/pwn
         7z a -tzip -snl link.zip ./s1/d >/dev/null
         mkdir -p s3/a; ln -s . s3/a/self; ln -s self/../.. s3/a/chain; tar -cf chain.tar -C s3 a
         tar -cf setuid.tar --mode=4755 -C s2 d",
    );
    for name in ["link.tar", "up.tar", "link.zip", "chain.tar", "setuid.tar"] {
        let dest = root.join(format!("out-{name}"));
        let archive = open(&root.join(name), None).unwrap();
        let _ = extract(&archive, &[], &dest, None);
        assert!(children(&root.join("outside")).is_empty(), "{name} escaped");
        assert!(!root.join("d").exists(), "{name} traversed");
        assert!(fs::symlink_metadata(dest.join("a/chain")).is_err());
    }
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(root.join("out-setuid.tar/d/pwn")).unwrap().permissions().mode();
    assert_eq!(mode & 0o7000, 0);
}

#[test]
fn conflicts() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("f.txt"), "new").unwrap();
    let zip = tmp.path().join("c.zip");
    create(&[tmp.path().join("f.txt")], &zip, Format::Zip, None, &Ctx::default()).unwrap();
    let archive = open(&zip, None).unwrap();
    let dest = tmp.path().join("d");
    fs::create_dir(&dest).unwrap();
    fs::write(dest.join("f.txt"), "old").unwrap();
    let run = |c| archive.extract(&[], &dest, c, &Options::default(), &Ctx::default()).unwrap();
    run(Conflict::Skip);
    assert_eq!(read(dest.join("f.txt")), "old");
    run(Conflict::Rename);
    assert_eq!(read(dest.join("f (1).txt")), "new");
    run(Conflict::Overwrite);
    assert_eq!(read(dest.join("f.txt")), "new");
}

#[test]
fn odd_inputs() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(
        root,
        "echo data > plain.txt; gzip -k plain.txt; xz -k plain.txt; printf garbage > junk.zip
         head -c 100000 /dev/urandom > big; tar -czf full.tar.gz big; head -c 500 full.tar.gz > cut.tar.gz",
    );
    for name in ["plain.txt.gz", "plain.txt.xz"] {
        let archive = open(&root.join(name), None).unwrap();
        let dest = root.join(format!("o-{name}"));
        extract(&archive, &[], &dest, None).unwrap();
        assert_eq!(read(dest.join("plain.txt")), "data\n", "{name}");
    }
    assert!(open(&root.join("junk.zip"), None).is_err());
    assert!(open(&root.join("cut.tar.gz"), None).is_err());

    let ctx = Ctx::default();
    ctx.cancel();
    let result = create(&[root.join("big")], &root.join("n.7z"), Format::SevenZip, None, &ctx);
    assert!(matches!(result, Err(Error::Cancelled)));
    assert!(!root.join("n.7z").exists());
    assert!(!children(root).iter().any(|p| p.to_string_lossy().contains(".oxidizip-")));
}

fn pw(p: &str) -> Options {
    Options { password: Some(p.into()), ..Options::default() }
}

#[test]
fn add_rejects_wrong_password_and_reports_replacements() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(root, "mkdir k; echo old > r.txt; echo new > k/r.txt; echo x > k/x");
    for (name, flags) in [("a.zip", "-mem=AES256"), ("a.7z", "-mhe=off")] {
        sh(root, &format!("7z a {flags} -pgood -- {name} r.txt >/dev/null"));
        let archive = open(&root.join(name), None).unwrap();
        let input = [root.join("k/r.txt")];
        assert_eq!(archive.replaced_by(&input, &Ctx::default()).unwrap(), [PathBuf::from("r.txt")]);
        let ctx = Ctx::default();
        assert!(matches!(archive.add(&input, &pw("typo"), &ctx), Err(Error::WrongPassword)));
        let none = Options::default();
        assert!(matches!(archive.add(&input, &none, &ctx), Err(Error::NeedPassword)));
        archive.test(&pw("good"), &ctx).unwrap();
    }
}

#[test]
fn modify_keeps_permissions_and_uses_signature() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(root, "echo a > a; echo b > b; 7z a -tzip private.apk a >/dev/null; chmod 600 private.apk");
    let path = root.join("private.apk");
    let ctx = Ctx::default();
    open(&path, None).unwrap().add(&[root.join("b")], &Options::default(), &ctx).unwrap();
    open(&path, None).unwrap().delete(&["a".into()], &Options::default(), &ctx).unwrap();
    assert_eq!(open(&path, None).unwrap().entries.len(), 1);
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn archive_cannot_swallow_itself() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(root, "mkdir d; echo a > d/a; 7z a d/z.zip d/a >/dev/null; ln -s d alias");
    let ctx = Ctx::default();
    let archive = open(&root.join("d/z.zip"), None).unwrap();
    assert!(archive.add(&[root.join("d")], &Options::default(), &ctx).is_err());
    let out = root.join("alias/new.7z");
    assert!(create(&[root.join("d")], &out, Format::SevenZip, None, &ctx).is_err());
}

#[test]
fn corrupt_compressed_tar_is_detected() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(root, "head -c 100000 /dev/urandom > big; tar -czf c.tar.gz big");
    let mut data = fs::read(root.join("c.tar.gz")).unwrap();
    let middle = data.len() / 2;
    data[middle] ^= 0xff;
    fs::write(root.join("c.tar.gz"), data).unwrap();
    // Смотря куда попал байт, повреждение видно уже при открытии — это тоже обнаружение.
    let Ok(archive) = open(&root.join("c.tar.gz"), None) else {
        return;
    };
    assert!(archive.test(&Options::default(), &Ctx::default()).is_err());
    let dest = root.join("out");
    assert!(extract(&archive, &[], &dest, None).is_err());
    assert!(children(&dest).is_empty());
}

#[test]
fn selection_cannot_leak_links_or_overwrite_twins() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(
        root,
        "mkdir -p s/a/b s/c; ln -s ../../victim s/a/b/link; echo 1 > s/a/f; echo 2 > s/c/f
         tar -cf t.tar -C s a c",
    );
    let archive = open(&root.join("t.tar"), None).unwrap();
    for (i, selection) in ["a/b/link", "a/b"].into_iter().enumerate() {
        let dest = root.join(format!("o{i}"));
        let warnings = extract(&archive, &[selection], &dest, None).unwrap();
        assert!(!warnings.is_empty());
        for path in [dest.join("link"), dest.join("b/link")] {
            assert!(fs::symlink_metadata(path).is_err(), "{selection} leaked a link");
        }
    }
    let dest = root.join("twins");
    assert!(archive.clashes(&["a/f".into(), "c/f".into()], &dest));
    extract(&archive, &["a/f", "c/f"], &dest, None).unwrap();
    assert_eq!(read(dest.join("f")), "1\n");
    assert_eq!(read(dest.join("f (1)")), "2\n");
}

#[test]
fn listing_quirks() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(
        root,
        "echo data > one.txt; xz -k one.txt; 7z a p.7z one.txt >/dev/null; 7z a z.zip one.txt >/dev/null
         python3 -I -c 'import zipfile;z=zipfile.ZipFile(\"z.zip\",\"a\");z.comment=b\"x\\n----------\\nPath = forged\\n\\n\";z.close()'",
    );
    let zip = open(&root.join("z.zip"), None).unwrap();
    assert!(!zip.entries.iter().any(|e| e.path == Path::new("forged")), "{:?}", zip.entries);
    let opts = Options { codepage: Some(866), ..Options::default() };
    Archive::open(&root.join("p.7z"), &opts, &Ctx::default()).unwrap();
    let xz = open(&root.join("one.txt.xz"), None).unwrap();
    extract(&xz, &["one.txt"], &root.join("sel"), None).unwrap();
    assert_eq!(read(root.join("sel/one.txt")), "data\n");
}

#[test]
fn read_only_formats() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(
        root,
        "mkdir in; echo payload > in/f.txt
         for f in iso9660 cpio ar xar v7tar; do bsdtar -cf s-$f --format=$f -C in f.txt; done
         for f in lz4 lzma lzip; do bsdtar -cf s-$f.tar.$f --$f -C in f.txt; done
         bsdtar -cf s-z.tar.Z -Z -C in f.txt; 7z a -twim s.wim ./in/f.txt >/dev/null",
    );
    let mut failed = Vec::new();
    for sample in children(root).into_iter().filter(|p| p.is_file()) {
        let dest = root.join(format!("o-{}", sample.file_name().unwrap().to_string_lossy()));
        let result = open(&sample, None).and_then(|a| extract(&a, &[], &dest, None));
        if result.is_err() || fs::read_to_string(dest.join("f.txt")).ok().as_deref() != Some("payload\n") {
            failed.push(format!("{}: {result:?}", sample.display()));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

#[test]
fn escaping_link_is_a_warning_not_a_failure() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(
        root,
        "mkdir in; echo ok > in/f; ln -s ../../x in/up
         cd in; 7z a -tzip -snl ../l.zip f up >/dev/null; 7z a -snl ../l.7z f up >/dev/null",
    );
    for name in ["l.zip", "l.7z"] {
        let dest = root.join(format!("o-{name}"));
        let warnings = extract(&open(&root.join(name), None).unwrap(), &[], &dest, None).unwrap();
        assert_eq!(read(dest.join("f")), "ok\n");
        assert!(fs::symlink_metadata(dest.join("up")).is_err(), "{name}");
        assert!(!warnings.is_empty(), "{name}");
    }
}

#[test]
fn read_only_archive_is_not_writable() {
    let tmp = TempDir::new().unwrap();
    sh(tmp.path(), "echo a > a; 7z a r.zip a >/dev/null; chmod 400 r.zip");
    assert!(!open(&tmp.path().join("r.zip"), None).unwrap().writable());
}

#[test]
fn cp866_zip() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    // zipfile сам ставит флаг UTF-8, поэтому пишем заглушку и заменяем байты имени.
    sh(
        root,
        "python3 -I -c 'import zipfile
i=zipfile.ZipInfo(\"QQQQQQ.txt\"); i.create_system=0
with zipfile.ZipFile(\"r.zip\",\"w\") as z: z.writestr(i,\"x\")
d=open(\"r.zip\",\"rb\").read().replace(b\"QQQQQQ\",\"Привет\".encode(\"cp866\"))
open(\"r.zip\",\"wb\").write(d)'",
    );
    let opts = Options { codepage: Some(866), ..Options::default() };
    let ctx = Ctx::default();
    let archive = Archive::open(&root.join("r.zip"), &opts, &ctx).unwrap();
    assert_eq!(archive.entries[0].path, Path::new("Привет.txt"));
    for (i, selection) in [vec![], vec![PathBuf::from("Привет.txt")]].into_iter().enumerate() {
        let dest = root.join(format!("o{i}"));
        archive.extract(&selection, &dest, Conflict::Skip, &opts, &ctx).unwrap();
        assert_eq!(read(dest.join("Привет.txt")), "x");
    }
}

#[test]
fn cancel_during_extraction_leaves_nothing() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(root, "head -c 150000000 /dev/urandom > big; 7z a -mx=1 b.7z big >/dev/null");
    let archive = open(&root.join("b.7z"), None).unwrap();
    let ctx = Ctx::default();
    let canceller = ctx.clone();
    let dest = root.join("out");
    let watched = dest.clone();
    let thread = std::thread::spawn(move || {
        while !watched.exists() || fs::read_dir(&watched).unwrap().next().is_none() {
            std::thread::yield_now();
        }
        canceller.cancel();
    });
    let result = archive.extract(&[], &dest, Conflict::Skip, &Options::default(), &ctx);
    thread.join().unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert!(children(&dest).is_empty());
}

/// zip как из Windows: имена в CP866 без флага UTF-8.
fn cp866_archive(zip: &Path, names: &[(&str, bool)]) {
    let list: Vec<String> =
        names.iter().map(|(n, legacy)| format!("('{n}',{})", u8::from(*legacy))).collect();
    let script = format!(
        "import zipfile,sys
names=[{}]
subs=[]
with zipfile.ZipFile(sys.argv[1],'w') as z:
    for i,(n,legacy) in enumerate(names):
        raw=n.encode('cp866') if legacy else b''
        stub=(chr(65+i)*len(raw)) if legacy else n
        info=zipfile.ZipInfo(stub); info.create_system=0
        z.writestr(info,n)
        if legacy: subs.append((stub.encode(),raw))
d=open(sys.argv[1],'rb').read()
for a,b in subs: d=d.replace(a,b)
open(sys.argv[1],'wb').write(d)",
        list.join(",")
    );
    let ok = Command::new("python3").args(["-I", "-c", &script]).arg(zip).status().unwrap();
    assert!(ok.success());
}

#[test]
fn cp866_awkward_names() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let long = "ы".repeat(140);
    cp866_archive(
        &root.join("w.zip"),
        &[("папка/шаг/письмо", true), ("папка/урок", true), ("папка/новый", false), (&long, true)],
    );
    let opts = Options { codepage: Some(866), ..Options::default() };
    let ctx = Ctx::default();
    let archive = Archive::open(&root.join("w.zip"), &opts, &ctx).unwrap();
    let dest = root.join("all");
    let warnings = archive.extract(&[], &dest, Conflict::Skip, &opts, &ctx).unwrap();
    for name in ["папка/шаг/письмо", "папка/урок", "папка/новый"] {
        assert_eq!(read(dest.join(name)), name);
    }
    // Слишком длинное имя не срывает распаковку, а даёт предупреждение.
    assert!(!warnings.is_empty());
    assert_eq!(children(&dest).len(), 2);
    let dest = root.join("one");
    archive.extract(&["папка".into()], &dest, Conflict::Skip, &opts, &ctx).unwrap();
    assert_eq!(read(dest.join("папка/урок")), "папка/урок");
    assert_eq!(read(dest.join("папка/шаг/письмо")), "папка/шаг/письмо");
}

#[test]
fn password_is_checked_even_for_odd_names_and_volumes_are_read_only() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    sh(
        root,
        "printf x > \"$(printf 'n\\nl')\"; 7z a -pgood -mem=AES256 a.zip n* >/dev/null; echo y > b
         head -c 3000 /dev/urandom > big; 7z a -v1k v.7z big >/dev/null",
    );
    let ctx = Ctx::default();
    let archive = open(&root.join("a.zip"), None).unwrap();
    let result = archive.add(&[root.join("b")], &pw("typo"), &ctx);
    assert!(matches!(result, Err(Error::WrongPassword)), "{result:?}");
    assert!(!open(&root.join("v.7z.001"), None).unwrap().writable());
}

#[test]
fn fallback_extraction_does_not_duplicate() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let long = format!("папка/{}", "ы".repeat(140));
    cp866_archive(&root.join("d.zip"), &[("папка/урок", true), (&long, true)]);
    let opts = Options { codepage: Some(866), ..Options::default() };
    let ctx = Ctx::default();
    let archive = Archive::open(&root.join("d.zip"), &opts, &ctx).unwrap();
    let selection: Vec<PathBuf> = vec!["папка/урок".into(), long.into()];
    let dest = root.join("out");
    let warnings = archive.extract(&selection, &dest, Conflict::Rename, &opts, &ctx).unwrap();
    assert_eq!(children(&dest), [dest.join("урок")], "{warnings:?}");
}
