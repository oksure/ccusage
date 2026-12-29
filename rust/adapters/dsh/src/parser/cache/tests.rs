use super::Snapshot;
use crate::Diagnostics;
use ccusage_adapter_common::billing::ModelPriceCache;
use ccusage_core::cost::PriceTable;
use ccusage_test_support::{Environment, fs_fixture};
use jiff::tz::TimeZone as JiffTimeZone;
use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
};

const HEADER: &str = concat!(
    "{\"type\":\"session\",\"id\":\"private-session\",\"cwd\":\"/private/work\",\"createdAt\":1785015039278}\n",
    "{\"type\":\"request/header\",\"data\":{\"header\":{\"config\":{\"provider\":\"deepseek\",\"model\":\"model-a\"}}}}\n",
);
const EVENT: &str = r#"{"type":"assistant/message","seq":9,"time":1785015046000,"data":{"message":"private-message","usage":{"inputTokens":5,"outputTokens":4,"cacheReadTokens":2,"cacheWriteTokens":3,"totalTokens":16}}}"#;

fn log_bytes() -> Vec<u8> {
    // A skippable zstd frame pads a small fixture above the cache threshold.
    let mut bytes = vec![0x50, 0x2a, 0x4d, 0x18, 0, 0, 0x10, 0];
    bytes.resize(8 + 1024 * 1024, 0);
    bytes.extend(zstd::stream::encode_all(format!("{HEADER}{EVENT}\n").as_bytes(), 1).unwrap());
    bytes
}

#[test]
fn roundtrip_raw_counts_and_reject_changes() {
    let fixture = fs_fixture!({"session.v4.jsonl.zstd":""});
    let log = fixture.path("session.v4.jsonl.zstd");
    let cache = fixture.path("cache");
    let original = log_bytes();
    fs::write(&log, &original).unwrap();
    Environment::with_var("CCUSAGE_DSH_CACHE_DIR", &cache).run(|| {
        let diagnostics = Diagnostics::new("dsh");
        let open = || Snapshot::open(&log).unwrap();
        let path = cache.join(open().name);
        let entries = open()
            .read(
                &mut ModelPriceCache::default(),
                &log,
                &JiffTimeZone::UTC,
                PriceTable::Display,
                &diagnostics,
            )
            .unwrap();
        assert_eq!(entries.entries.len(), 1);
        let cached = open()
            .restore(
                &mut ModelPriceCache::default(),
                &log,
                &JiffTimeZone::UTC,
                PriceTable::Display,
                &diagnostics,
            )
            .unwrap();
        assert_eq!(
            format!("{:?}", entries.entries),
            format!("{:?}", cached.entries)
        );
        assert_eq!(cached.entries[0].extra_total_tokens, 2);
        let bytes = fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("private"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::write(&path, b"corrupt").unwrap();
        assert!(
            open()
                .restore(
                    &mut ModelPriceCache::default(),
                    &log,
                    &JiffTimeZone::UTC,
                    PriceTable::Display,
                    &diagnostics
                )
                .is_none()
        );
        assert_eq!(
            open()
                .read(
                    &mut ModelPriceCache::default(),
                    &log,
                    &JiffTimeZone::UTC,
                    PriceTable::Display,
                    &diagnostics
                )
                .unwrap()
                .entries
                .len(),
            1
        );
        let old = fs::metadata(&log).unwrap().modified().unwrap();
        let mut changed = original.clone();
        changed[500] = 1;
        fs::write(&log, changed).unwrap();
        fs::File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(
            open()
                .restore(
                    &mut ModelPriceCache::default(),
                    &log,
                    &JiffTimeZone::UTC,
                    PriceTable::Display,
                    &diagnostics
                )
                .is_none()
        );
        fs::write(&log, original).unwrap();
        let more = zstd::stream::encode_all(
            format!("{}\n", EVENT.replace("\"seq\":9", "\"seq\":10")).as_bytes(),
            1,
        )
        .unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(&more)
            .unwrap();
        assert_eq!(
            open()
                .read(
                    &mut ModelPriceCache::default(),
                    &log,
                    &JiffTimeZone::UTC,
                    PriceTable::Display,
                    &diagnostics
                )
                .unwrap()
                .entries
                .len(),
            2
        );
        assert_eq!(
            open()
                .restore(
                    &mut ModelPriceCache::default(),
                    &log,
                    &JiffTimeZone::UTC,
                    PriceTable::Display,
                    &diagnostics
                )
                .unwrap()
                .entries
                .len(),
            2
        );
        assert!(diagnostics.is_empty());
        fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(&more[..more.len() / 2])
            .unwrap();
        let before = fs::read(&path).unwrap();
        assert_eq!(
            open()
                .read(
                    &mut ModelPriceCache::default(),
                    &log,
                    &JiffTimeZone::UTC,
                    PriceTable::Display,
                    &diagnostics
                )
                .unwrap()
                .entries
                .len(),
            2
        );
        assert!(!diagnostics.is_empty());
        assert_eq!(before, fs::read(&path).unwrap());
        assert!(
            open()
                .restore(
                    &mut ModelPriceCache::default(),
                    &log,
                    &JiffTimeZone::UTC,
                    PriceTable::Display,
                    &diagnostics
                )
                .is_none()
        );
    });
}

#[test]
fn insecure_or_symlinked_locations_fall_back() {
    let fixture = fs_fixture!({"session.jsonl.zstd":""});
    let log = fixture.path("session.jsonl.zstd");
    fs::write(&log, log_bytes()).unwrap();
    let dir = fixture.create_dir_all("other");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let link = fixture.path("link");
    symlink(&dir, &link).unwrap();
    for path in [&dir, &link] {
        Environment::with_var("CCUSAGE_DSH_CACHE_DIR", path)
            .run(|| assert!(Snapshot::open(&log).is_none()));
    }
}
