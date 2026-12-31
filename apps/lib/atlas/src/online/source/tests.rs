use super::*;
fn fixture(url: &str, _: usize) -> std::io::Result<http::Response> {
    let body = if url == BASE {
        br#"{"tiles":["https://tiles.openfreemap.org/planet/20261227_test/{z}/{x}/{y}.pbf"],"minzoom":0,"maxzoom":14}"#.to_vec()
    } else {
        assert_eq!(
            url,
            "https://tiles.openfreemap.org/planet/20261227_test/14/8415/5384.pbf"
        );
        b"\x1a\x18\x0a\x05water\x12\x0d\x18\x03\x22\x09\x09\x00\x00\x12\x10\x00\x00\x10\x0f\x28\x10"
            .to_vec()
    };
    Ok(http::Response {
        status: 200,
        headers: vec![("Cache-Control".into(), "public, max-age=3600".into())],
        body,
    })
}

#[test]
fn reject_other_hosts_and_non_cacheable_responses() {
    assert_eq!(
        revision(&fixture(BASE, 1).unwrap().body).as_deref(),
        Some("20261227_test")
    );
    let metadata = String::from_utf8(fixture(BASE, 1).unwrap().body).unwrap();
    for bad in ["../other", "x/y", "x?y", ""] {
        assert!(revision(metadata.replace("20261227_test", bad).as_bytes()).is_none());
    }
    assert!(revision(
        br#"{"tiles":["https://example.org/planet/x/{z}/{x}/{y}.pbf"],"minzoom":0,"maxzoom":14}"#
    )
    .is_none());
    let mut r = fixture(BASE, 1).unwrap();
    r.headers.push(("cache-control".into(), "no-store".into()));
    assert!(expiry(&r).is_none());
}

#[test]
fn offline_reopen_uses_saved_geometry_without_requesting_metadata() {
    let dir = std::env::temp_dir().join(format!("atlas-reopen-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let open = || Source {
        pieces: vec![],
        downloads: None,
        fetch: Box::new(fixture),
        store: Store::open(dir.clone()),
        revision: None,
        retry: Instant::now(),
        used: 0,
        issue: None,
    };
    let tile = Tile(14, 8415, 5384);
    let dam = super::super::DAM;
    open().load(dam, &[tile], true, || true).unwrap();
    let mut offline = open();
    offline.fetch = Box::new(|_, _| panic!());
    assert!(offline.load(dam, &[tile], false, || true).is_some());
    assert!(offline
        .load(dam, &[Tile(14, 8415, 5385)], false, || true)
        .is_none());
    let mut warm = open();
    warm.fetch = Box::new(|_, _| panic!());
    assert!(warm.load(dam, &[tile], true, || true).is_some());
    assert_eq!(warm.used, 0);
    let slot = dir.join("maps.ofm0");
    let mut bytes = std::fs::read(&slot).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(slot, bytes).unwrap();
    assert!(open().load(dam, &[tile], false, || true).is_none());
    open().load(dam, &[tile], true, || true).unwrap();
    open().load(dam, &[tile], false, || true).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

use super::super::{Online, DAM};
use std::sync::mpsc;

fn test_source(
    fetch: impl FnMut(&str, usize) -> std::io::Result<http::Response> + Send + 'static,
) -> Source {
    let mut source = Source::open(Arc::default());
    source.downloads = None;
    source.fetch = Box::new(fetch);
    source.store =
        Store::open(std::env::temp_dir().join(format!("atlas-absent-{}", std::process::id())));
    source
}

#[test]
fn going_offline_during_metadata_prevents_the_next_get() {
    let mut online = Online::default();
    let (began, started) = mpsc::channel();
    let (finish, ready) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    online.source = Some(test_source(move |url, limit| {
        assert_eq!(url, BASE);
        began.send(()).unwrap();
        ready.recv_timeout(timeout).unwrap();
        fixture(url, limit)
    }));
    online.start(DAM, vec![Tile(14, 8415, 5384)], Instant::now(), true);
    started.recv_timeout(timeout).unwrap();
    online.pause();
    finish.send(()).unwrap();
    let job = online.pending.take().unwrap();
    assert!(job.active.is_none());
    let (source, data) = job.reply.recv_timeout(timeout).unwrap();
    assert!(data.is_none());
    assert_eq!(source.used, fixture(BASE, 1).unwrap().body.len());
    assert!(online.view.is_empty() && online.wake().is_none());
}

#[test]
fn reuse_overlap_and_stop_at_the_session_limit() {
    let (send, requests) = mpsc::channel();
    let mut source = test_source(move |url, _| {
        send.send(url.to_string()).unwrap();
        if url == BASE {
            return fixture(BASE, 1);
        }
        Ok(http::Response {
            status: 200,
            headers: vec![],
            body: vec![],
        })
    });
    let tile = Tile(14, 8414, 5384);
    source.load(DAM, &[tile], true, || true).unwrap();
    source
        .load(DAM, &[tile, Tile(14, 8415, 5384)], true, || true)
        .unwrap();
    assert_eq!(requests.try_iter().count(), 3);
    source.used = CAP;
    assert!(source
        .load(DAM, &[Tile(14, 8415, 5385)], true, || true)
        .is_none());
    assert!(requests.try_recv().is_err());
}

#[test]
fn partial_cover_never_combines_different_editions() {
    let dir = std::env::temp_dir().join(format!("atlas-partial-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let tiles = [Tile(14, 8414, 5384), Tile(14, 8415, 5384)];
    let mut source = test_source(|url, limit| {
        if url.ends_with("/8414/5384.pbf") {
            assert!(url.starts_with(&format!("{BASE}/20261227_test/")));
            return Ok(http::Response {
                status: 404,
                headers: vec![],
                body: vec![],
            });
        }
        fixture(url, limit)
    });
    source.store = Store::open(dir.clone());
    source.store.put(tiles[0], "old", now() + 600, &[]).unwrap();
    let ground = source.load(DAM, &tiles, true, || true).unwrap();
    assert_eq!(ground.parts.len(), 1);
    assert_eq!(ground.parts[0].0, tiles[1].bounds(DAM));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "requires six local Amsterdam PBFs in ATLAS_SAMPLE"]
fn dam_sample() {
    let dir = std::env::temp_dir().join(format!("atlas-dam-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let tiles: Vec<_> = (8414..=8415)
        .flat_map(|x| (5383..=5385).map(move |y| Tile(14, x, y)))
        .collect();
    let interest = Arc::new(Mutex::new(Interest::default()));
    interest.lock().unwrap().set(tiles.clone());
    let mut first = test_source(fixture);
    first.store = Store::open(dir.clone());
    first.downloads = Downloads::start(interest, |work| {
        let Tile(_, x, y) = work.tile;
        let root = std::path::PathBuf::from(std::env::var_os("ATLAS_SAMPLE").unwrap());
        Ok(http::Response {
            body: std::fs::read(root.join(format!("{x}-{y}.pbf")))?,
            ..fixture(BASE, 1)?
        })
    });
    let ground = first.load(DAM, &tiles, true, || true).unwrap();
    assert_eq!(ground.parts.len(), 6);
    let mut offline = test_source(|_, _| panic!());
    offline.store = Store::open(dir.clone());
    let ground = offline.load(DAM, &tiles, false, || true).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(ground.parts.len(), 6);
    assert!(ground.parts.iter().all(|(_, part)| !part.roads.is_empty()));
}

#[test]
fn cache_directives_and_age_limit_reuse() {
    let mut r = fixture(BASE, 1).unwrap();
    r.headers.push(("Age".into(), "3600".into()));
    assert_eq!(expiry(&r), None);
    r.headers.pop();
    for value in [
        "no-cache",
        "no-store",
        "No-Cache=\"field\"",
        "must-revalidate",
        "max-age=1",
    ] {
        r.headers.truncate(1);
        r.headers.push(("cache-control".into(), value.into()));
        assert_eq!(expiry(&r), None);
    }
}
