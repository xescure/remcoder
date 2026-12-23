use std::fs::{self, File};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use made_up::{FramesMade, made_up_replay};
use remcoder::archive::{
    MAGIC, PackOptions, Packed, Profile, WRITTEN_BY, pack, several_at_once, unpack,
};
use remcoder::codec::Level;
use remcoder::codec::column::BODIES;
use remcoder::container::column::HEADER;
use sha2::{Digest, Sha256};

mod made_up;

const FAILED: i32 = 1;
const USAGE_ERROR: i32 = 2;
const DAMAGED_OR_NOT_AN_ARCHIVE: i32 = 3;
const OUTPUT_EXISTS: i32 = 4;

#[test]
fn made_up_replay_restores_exactly_and_every_frame_is_accounted_for() {
    let (file, made) = made_up_replay();
    assert_eq!(
        made,
        FramesMade {
            frames: 600,
            snappy: 450,
            by_our_compressor: 275,
            by_the_snap_crate: 100,
            unusual: 50,
            broken: 25
        }
    );
    let container_level_only = PackOptions {
        level: Level::Raw,
        ..PackOptions::default()
    };
    let Packed { archive, report } = pack(&file, &container_level_only).unwrap();
    assert_eq!(unpack(&archive).unwrap(), file);

    let counts = &report.counts;
    assert_eq!(counts.frames, made.frames);
    assert_eq!(counts.snappy_frames, made.snappy);
    assert_eq!(counts.snappy_kept_raw, made.broken);
    let snap_streams_that_differ_at_least = made.by_the_snap_crate / 2;
    assert!(counts.snappy_side_info >= made.unusual + snap_streams_that_differ_at_least);
    assert!(counts.snappy_recompressed >= made.by_our_compressor);
    assert_eq!(
        counts.snappy_recompressed + counts.snappy_side_info + counts.snappy_kept_raw,
        counts.snappy_frames
    );
    assert_eq!(report.tail(), 0);
    assert_eq!(report.column(HEADER).0, 16);
    assert!(report.column(BODIES).0 > file.len() as u64);
    assert!(
        archive.len() < file.len(),
        "archive {}, file {}",
        archive.len(),
        file.len()
    );
}

#[test]
fn made_up_replay_cut_inside_a_frame_restores_exactly() {
    let (file, made) = made_up_replay();
    for cut in [file.len() / 2, file.len() - 1, 17, 16, 15] {
        let part = &file[..cut];
        let Packed { archive, report } = pack(part, &PackOptions::default()).unwrap();
        assert_eq!(unpack(&archive).unwrap(), part);
        assert!(report.counts.frames < made.frames);
        assert!(report.tail() > 0 || cut == 16, "cut at {cut}");
    }
}

#[test]
fn packs_at_once_on_one_pool_give_the_archives_of_packs_alone_at_any_pool_size() {
    let (file, _) = made_up_replay();
    let files = [
        &file[..],
        &file[..file.len() / 2],
        &file[..file.len() * 2 / 3],
        &file[..],
    ];
    let pool = |threads| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap()
    };
    for profile in Profile::ALL {
        let options = PackOptions {
            profile,
            ..PackOptions::default()
        };
        let archive = |file: &&[u8]| pack(file, &options).unwrap().archive;
        let alone: Vec<Vec<u8>> = pool(1).install(|| files.iter().map(archive).collect());
        for (threads, at_once) in [(1, 2), (2, 4), (3, 2), (7, 3)] {
            let at_once = NonZeroUsize::new(at_once).unwrap();
            let together = several_at_once(&files, at_once, &[pool(threads)], |_, _| (), archive);
            assert_eq!(
                together, alone,
                "{profile:?}, {threads} threads, {at_once} at once"
            );
        }
    }
}

#[test]
fn real_replays_in_the_directory_named_by_remcoder_replays_restore_exactly() {
    let Some(dir) = std::env::var_os("REMCODER_REPLAYS") else {
        eprintln!("skipped: REMCODER_REPLAYS is not set");
        return;
    };
    let mut replays: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| ends_in_dem_not_a_partial_download(path))
        .collect();
    replays.sort();
    assert!(!replays.is_empty(), "no *.dem in {dir:?}");
    for path in replays {
        let file = fs::read(&path).unwrap();
        let Packed { archive, report } = pack(&file, &PackOptions::default()).unwrap();
        assert_eq!(unpack(&archive).unwrap(), file, "{}", path.display());
        eprintln!(
            "{}: {} bytes, archive {} bytes",
            path.display(),
            report.original,
            report.archive
        );
        assert_eq!(report.tail(), 0, "{}", path.display());
        assert_eq!(report.counts.snappy_kept_raw, 0, "{}", path.display());
    }
}

fn ends_in_dem_not_a_partial_download(path: &std::path::Path) -> bool {
    path.extension().is_some_and(|e| e == "dem")
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run(args: &[&str]) -> Ran {
    let out = Command::new(env!("CARGO_BIN_EXE_remcoder"))
        .args(args)
        .output()
        .unwrap();
    Ran {
        code: out.status.code().unwrap(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

fn scratch(name: &str) -> (PathBuf, impl Fn(&str) -> String) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let inside = dir.clone();
    (dir, move |file: &str| {
        inside.join(file).to_str().unwrap().to_string()
    })
}

#[test]
fn command_line_packs_unpacks_and_never_overwrites() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-round-trip");
    fs::write(path("match.dem"), &replay).unwrap();

    let ran = run(&["pack", &path("match.dem"), "--details"]);
    let no_progress_drawn_off_a_terminal = "";
    assert_eq!(
        (ran.code, ran.stderr.as_str()),
        (0, no_progress_drawn_off_a_terminal),
        "{}",
        ran.stdout
    );
    assert!(ran.stdout.contains("snappy side info"), "{}", ran.stdout);
    assert!(ran.stdout.contains("not understood: 25 snappy frames"));
    assert!(ran.stdout.contains(&path("match.dem.remc")));
    assert_eq!(fs::read(path("match.dem")).unwrap(), replay);
    let archive = fs::read(path("match.dem.remc")).unwrap();

    let ran = run(&["pack", &path("match.dem")]);
    assert_eq!(ran.code, OUTPUT_EXISTS, "{}", ran.stderr);
    assert!(
        ran.stderr.contains("refusing to overwrite"),
        "{}",
        ran.stderr
    );
    assert_eq!(fs::read(path("match.dem.remc")).unwrap(), archive);

    let ran = run(&["verify", &path("match.dem.remc"), "--details"]);
    let sha256 = remcoder::archive::hex(&Sha256::digest(&replay));
    assert!(ran.code == 0 && ran.stdout.contains("restores exactly"));
    assert!(ran.stdout.contains(&sha256), "{}", ran.stdout);

    let unpack_to_the_existing_original = run(&["unpack", &path("match.dem.remc")]);
    assert_eq!(
        unpack_to_the_existing_original.code, OUTPUT_EXISTS,
        "{}",
        unpack_to_the_existing_original.stderr
    );

    let ran = run(&[
        "unpack",
        &path("match.dem.remc"),
        "-o",
        &path("restored.dem"),
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(fs::read(path("restored.dem")).unwrap(), replay);

    let mut bad = archive.clone();
    let middle = bad.len() / 2;
    bad[middle] ^= 1;
    fs::write(path("bad.remc"), bad).unwrap();
    let ran = run(&["unpack", &path("bad.remc")]);
    assert_eq!(ran.code, DAMAGED_OR_NOT_AN_ARCHIVE, "{}", ran.stderr);
    assert!(!dir.join("bad").exists());
    let damaged = run(&["verify", &path("bad.remc")]);
    assert_eq!(damaged.code, DAMAGED_OR_NOT_AN_ARCHIVE);
    let lines: Vec<&str> = damaged.stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{}", damaged.stderr);
    assert!(
        lines[0].ends_with("error: the archive is damaged and cannot be restored"),
        "{}",
        damaged.stderr
    );
    let damaged = run(&["verify", &path("bad.remc"), "--details"]);
    assert_eq!(damaged.code, DAMAGED_OR_NOT_AN_ARCHIVE);
    let cause = damaged
        .stderr
        .lines()
        .find(|line| line.trim_start().starts_with("cause"))
        .unwrap_or_default();
    assert!(cause.contains("restoring "), "{}", damaged.stderr);
    assert!(!cause.contains("ColumnKey"), "{}", damaged.stderr);
    let parts: Vec<&str> = cause.split(": ").collect();
    let mut said_once = parts.clone();
    said_once.sort_unstable();
    said_once.dedup();
    assert_eq!(said_once.len(), parts.len(), "{cause}");
    assert_eq!(
        run(&["verify", &path("match.dem")]).code,
        DAMAGED_OR_NOT_AN_ARCHIVE
    );
    assert_eq!(
        run(&["info", &path("match.dem")]).code,
        DAMAGED_OR_NOT_AN_ARCHIVE
    );

    assert_eq!(run(&["pack", &path("no-such-file")]).code, FAILED);
    assert_eq!(run(&["pack"]).code, USAGE_ERROR);
    assert_eq!(
        run(&["pack", &path("match.dem"), "--level", "best"]).code,
        USAGE_ERROR
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn command_line_reports_sizes_as_json_and_is_the_same_at_any_thread_count() {
    let (replay, made) = made_up_replay();
    let (dir, path) = scratch("cli-json");
    fs::write(path("match.dem"), &replay).unwrap();

    let ran = run(&[
        "pack",
        &path("match.dem"),
        "-o",
        &path("one.remc"),
        "--json",
        "--threads",
        "1",
        "--verify",
    ]);
    assert_eq!((ran.code, ran.stderr.as_str()), (0, ""));
    let report: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    let archive = fs::read(path("one.remc")).unwrap();
    assert_eq!(report["original_bytes"], replay.len());
    assert_eq!(report["archive_bytes"], archive.len());
    assert_eq!(report["requested_level"], "entities");
    assert_eq!(report["level"], "entities");
    assert_eq!(report["stepped_down"].as_array().unwrap().len(), 0);
    assert_eq!(report["format"], "experimental");
    assert_eq!(report["profile"], "balanced");
    assert_eq!(report["verified"], true);
    assert_eq!(report["frames"]["total"], made.frames);
    assert_eq!(report["frames"]["snappy_kept_raw"], made.broken);
    assert_eq!(report["not_understood"]["tail_bytes"], 0);
    let coded_bytes_of = |list: &str| -> u64 {
        report[list]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["coded_bytes"].as_u64().unwrap())
            .sum()
    };
    let header = report["header_bytes"].as_u64().unwrap();
    assert_eq!(coded_bytes_of("columns") + header, archive.len() as u64);
    assert_eq!(coded_bytes_of("layers") + header, archive.len() as u64);
    let layer_and_coding = |report: &serde_json::Value, name: &str| {
        let column = report["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|column| column["name"] == name)
            .unwrap_or_else(|| panic!("no column named {name}"));
        (column["layer"].clone(), column["coding"].clone())
    };
    assert_eq!(
        layer_and_coding(&report, "frame commands"),
        ("container".into(), "varint".into())
    );

    let ran = run(&["info", &path("one.remc"), "--json"]);
    let info: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(info["columns"], report["columns"]);
    assert_eq!(info["sha256"], report["sha256"]);
    assert_eq!(info["level"], "entities");
    assert_eq!(info["profile"], "balanced");
    assert_eq!(info["verified"], true);
    assert_eq!(info["written_by"], WRITTEN_BY);
    assert_eq!(report["written_by"], WRITTEN_BY);
    assert_eq!(info["container_version"], 0);
    assert_eq!(info["codecs"], report["codecs"]);
    let codecs: Vec<(&str, &str)> = report["codecs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|codec| {
            (
                codec["stage"].as_str().unwrap(),
                codec["name"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        codecs,
        [
            ("level", "entities"),
            ("message codec", "fields"),
            ("entity codec", "class fields"),
            ("back end", "lzma")
        ]
    );
    let ran = run(&["info", &path("one.remc"), "--details"]);
    assert!(ran.code == 0 && ran.stdout.contains("frame commands"));
    let ran = run(&["info", &path("one.remc")]);
    assert!(ran.code == 0 && !ran.stdout.contains("frame commands"));

    let ran = run(&[
        "pack",
        &path("match.dem"),
        "-o",
        &path("five.remc"),
        "--threads",
        "5",
        "--verify",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(fs::read(path("five.remc")).unwrap(), archive);

    let ran = run(&[
        "pack",
        &path("match.dem"),
        "-o",
        &path("raw.remc"),
        "--level",
        "raw",
        "--json",
    ]);
    assert_eq!((ran.code, ran.stderr.as_str()), (0, ""));
    let raw: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(raw["requested_level"], "raw");
    assert_eq!(raw["level"], "raw");
    assert_eq!(
        layer_and_coding(&raw, "frame bodies"),
        ("raw".into(), "bytes".into())
    );
    let ran = run(&["unpack", &path("raw.remc"), "-o", &path("raw.dem")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(fs::read(path("raw.dem")).unwrap(), replay);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn command_line_documents_itself() {
    let help = run(&["--help"]);
    assert_eq!(help.code, 0);
    for expected in [
        "Examples:",
        "Exit codes:",
        "experimental",
        "pack",
        "unpack",
        "verify",
    ] {
        assert!(help.stdout.contains(expected), "{expected}");
    }
    for shell in ["bash", "zsh", "fish"] {
        let ran = run(&["completions", shell]);
        assert!(ran.code == 0 && ran.stdout.contains("remcoder"), "{shell}");
    }
    let man = run(&["man"]);
    assert!(man.code == 0 && man.stdout.contains(".TH remcoder 1"));
    let (dir, path) = scratch("cli-man");
    assert_eq!(run(&["man", &path("pages")]).code, 0);
    for page in ["remcoder.1", "remcoder-pack.1", "remcoder-unpack.1"] {
        assert!(dir.join("pages").join(page).is_file(), "{page}");
    }
    let pack_page = fs::read_to_string(dir.join("pages/remcoder-pack.1")).unwrap();
    let pack_help = run(&["pack", "--help"]).stdout;
    let mut documents = vec![pack_help, pack_page];
    for shell in ["bash", "zsh", "fish"] {
        documents.push(run(&["completions", shell]).stdout);
    }
    let documented_everywhere = [
        "profile",
        "verify",
        "light",
        "balanced",
        "max",
        "remove-original",
        "game-folder",
        "color",
        "always",
        "never",
        "details",
        "jobs",
    ];
    let hidden_debugging_option = "--level";
    let hidden_debugging_option_as_fish_names_it = "-l level";
    for document in &documents {
        let plain = with_roff_hyphens_unescaped(document);
        for expected in documented_everywhere {
            assert!(plain.contains(expected), "{expected} in {plain}");
        }
        assert!(
            !plain.contains(hidden_debugging_option)
                && !plain.contains(hidden_debugging_option_as_fish_names_it),
            "{plain}"
        );
    }
    let unpack_page = fs::read_to_string(dir.join("pages/remcoder-unpack.1")).unwrap();
    let mut unpack_documents = vec![unpack_page, run(&["unpack", "--help"]).stdout];
    unpack_documents.extend(documents.into_iter().skip(2));
    for document in &unpack_documents {
        let plain = with_roff_hyphens_unescaped(document);
        for expected in ["remove-archive", "color", "details", "jobs"] {
            assert!(plain.contains(expected), "{expected} in {plain}");
        }
    }
    for command in ["verify", "info"] {
        let page = fs::read_to_string(dir.join(format!("pages/remcoder-{command}.1"))).unwrap();
        for document in [page, run(&[command, "--help"]).stdout] {
            let plain = with_roff_hyphens_unescaped(&document);
            for expected in ["--color", "--details"] {
                assert!(plain.contains(expected), "{command}: {expected} in {plain}");
            }
            assert_eq!(plain.contains("--jobs"), command == "verify", "{plain}");
        }
    }
    let top = with_roff_hyphens_unescaped(&run(&["--help"]).stdout);
    for expected in ["--color", "--details", "Symbols:"] {
        assert!(top.contains(expected), "{expected} in {top}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

fn with_roff_hyphens_unescaped(document: &str) -> String {
    document.replace("\\-", "-")
}

#[test]
fn every_profile_restores_and_is_the_same_at_any_thread_count() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-profiles");
    fs::write(path("match.dem"), &replay).unwrap();
    let mut sizes = Vec::new();
    for profile in ["light", "balanced", "max"] {
        let pack_on = |threads: &str| {
            let name = path(&format!("{profile}-{threads}.remc"));
            let ran = run(&[
                "pack",
                &path("match.dem"),
                "--profile",
                profile,
                "--threads",
                threads,
                "-o",
                &name,
                "--json",
                "--verify",
            ]);
            assert_eq!((ran.code, ran.stderr.as_str()), (0, ""), "{profile}");
            let report: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
            assert_eq!(report["profile"], profile);
            assert_eq!(report["verified"], true);
            fs::read(name).unwrap()
        };
        let archive = pack_on("1");
        assert_eq!(pack_on("5"), archive, "{profile}");

        let name = path(&format!("{profile}-1.remc"));
        let restored = path(&format!("{profile}.dem"));
        let ran = run(&["unpack", &name, "-o", &restored]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert_eq!(fs::read(&restored).unwrap(), replay, "{profile}");
        let ran = run(&["info", &name, "--json"]);
        let info: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
        assert_eq!(info["profile"], profile);
        let ran = run(&["info", &name]);
        assert!(ran.stdout.contains(&format!("{profile} profile")));
        sizes.push(archive.len());
    }
    let (light, max) = (sizes[0], sizes[2]);
    assert!(light > max, "{sizes:?}");
    let profile_outside_pack = run(&["verify", &path("max-1.remc"), "--profile", "max"]);
    assert_eq!(profile_outside_pack.code, USAGE_ERROR);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_archive_packed_without_the_check_says_so_and_still_verifies() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-no-verify");
    fs::write(path("match.dem"), &replay).unwrap();
    let ran = run(&["pack", &path("match.dem")]);
    assert_eq!((ran.code, ran.stderr.as_str()), (0, ""));
    assert_eq!(ran.stdout.lines().count(), 1, "{}", ran.stdout);
    assert!(!ran.stdout.contains("exact"), "{}", ran.stdout);
    let ran = run(&[
        "pack",
        &path("match.dem"),
        "--json",
        "-o",
        &path("json.remc"),
    ]);
    let report: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(report["verified"], false);
    assert_eq!(report["seconds"]["verify"], 0.0);
    let unchecked = fs::read(path("match.dem.remc")).unwrap();
    assert_eq!(fs::read(path("json.remc")).unwrap(), unchecked);

    let ran = run(&["info", &path("match.dem.remc")]);
    assert!(
        ran.stdout.contains("no: packed without --verify"),
        "{}",
        ran.stdout
    );
    let ran = run(&["info", &path("match.dem.remc"), "--json"]);
    let info: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(info["verified"], false);
    let ran = run(&["verify", &path("match.dem.remc")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);

    let ran = run(&[
        "pack",
        &path("match.dem"),
        "-o",
        &path("checked.remc"),
        "--verify",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.trim_end().ends_with("exact"), "{}", ran.stdout);
    let ran = run(&["info", &path("checked.remc"), "--json"]);
    let info: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(info["verified"], true);
    let removed_option = run(&["pack", &path("match.dem"), "--no-verify"]);
    assert_eq!(removed_option.code, USAGE_ERROR);
    let checked = fs::read(path("checked.remc")).unwrap();
    let differ: Vec<usize> = (0..checked.len())
        .filter(|&i| checked[i] != unchecked[i])
        .collect();
    assert_eq!(checked.len(), unchecked.len());
    assert_eq!(differ.len(), 1);
    let verified_at = differ[0];
    assert_eq!((checked[verified_at], unchecked[verified_at]), (1, 2));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn files_with_no_command_are_packed_or_restored_beside_themselves() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-bare");
    fs::write(path("match.dem"), &replay).unwrap();

    let ran = run(&[&path("match.dem")]);
    assert_eq!((ran.code, ran.stderr.as_str()), (0, ""), "{}", ran.stdout);
    assert_eq!(ran.stdout.lines().count(), 1, "{}", ran.stdout);
    assert!(!ran.stdout.contains("exact"), "{}", ran.stdout);
    let archive = fs::read(path("match.dem.remc")).unwrap();
    let ran = run(&["info", &path("match.dem.remc"), "--json"]);
    let info: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(
        (&info["profile"], &info["verified"]),
        (&"balanced".into(), &false.into())
    );

    let ran = run(&[&path("match.dem")]);
    assert_eq!(ran.code, OUTPUT_EXISTS, "{}", ran.stderr);
    assert_eq!(listing(&dir), ["match.dem", "match.dem.remc"]);
    assert_eq!(fs::read(path("match.dem.remc")).unwrap(), archive);
    assert_eq!(run(&[&path("match.dem.remc")]).code, OUTPUT_EXISTS);

    fs::rename(path("match.dem"), path("kept.dem")).unwrap();
    let ran = run(&[&path("match.dem.remc")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(fs::read(path("match.dem")).unwrap(), replay);

    fs::remove_file(path("match.dem")).unwrap();
    fs::write(path("other.dem"), &replay[..replay.len() / 3]).unwrap();
    let ran = run(&[&path("match.dem.remc"), &path("other.dem")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(
        ran.stdout.contains("2 files") && ran.stdout.contains("2 done"),
        "{}",
        ran.stdout
    );
    assert!(!ran.stdout.contains("failed"), "{}", ran.stdout);
    assert_eq!(fs::read(path("match.dem")).unwrap(), replay);
    assert_eq!(
        run(&["verify", &path("other.dem.remc")]).code,
        0,
        "the packed one restores"
    );

    fs::write(path("renamed"), &archive).unwrap();
    let archive_without_its_extension = run(&[&path("renamed")]);
    assert_eq!(
        archive_without_its_extension.code, FAILED,
        "{}",
        archive_without_its_extension.stderr
    );
    assert!(
        archive_without_its_extension.stderr.contains("unpack -o"),
        "{}",
        archive_without_its_extension.stderr
    );

    assert_eq!(run(&[&path("kept.dem"), "--json"]).code, USAGE_ERROR);
    assert_eq!(
        run(&[&path("kept.dem"), "--profile", "max"]).code,
        USAGE_ERROR
    );
    let ran = run(&[]);
    assert_eq!(ran.code, USAGE_ERROR);
    assert!(ran.stderr.contains("Usage"), "{}", ran.stderr);
    fs::remove_dir_all(&dir).unwrap();
}

const IGNORABLE_SECTION: &[u8] = &[0xa1, 3, b'n', b'e', b'w'];
const REQUIRED_SECTION: &[u8] = &[0x21, 3, b'n', b'e', b'w'];

fn with_writer(archive: &[u8], version: &str) -> Vec<u8> {
    let writer_tag_at = MAGIC.len() + 1;
    let written_by_len = usize::from(archive[writer_tag_at + 1]);
    let mut rebuilt = archive[..=writer_tag_at].to_vec();
    rebuilt.push(u8::try_from(version.len()).unwrap());
    rebuilt.extend_from_slice(version.as_bytes());
    rebuilt.extend_from_slice(&archive[writer_tag_at + 2 + written_by_len..]);
    rebuilt
}

#[test]
fn foreign_magic_other_versions_and_unknown_sections_exit_3() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-formats");
    fs::write(path("match.dem"), &replay).unwrap();
    assert_eq!(run(&["pack", &path("match.dem"), "--level", "raw"]).code, 0);
    let archive = fs::read(path("match.dem.remc")).unwrap();
    assert_eq!(with_writer(&archive, WRITTEN_BY), archive);

    let mut foreign = archive.clone();
    foreign[..MAGIC.len()].copy_from_slice(b"FOREIGN!");
    let mut other = archive.clone();
    other[MAGIC.len()] = 7;
    let required = [&archive[..], REQUIRED_SECTION].concat();
    let newer = with_writer(&required, "999.0.0");
    let upgrade = format!("written by remcoder 999.0.0, this is {WRITTEN_BY}: upgrade to read it");
    for (name, bad, message) in [
        ("foreign", foreign, "not a remcoder archive"),
        (
            "other",
            other,
            "damaged: this version of remcoder does not know its container version 7",
        ),
        (
            "required",
            required,
            "damaged: this version of remcoder does not know its required section 33",
        ),
        ("newer", newer, upgrade.as_str()),
    ] {
        fs::write(path(&format!("{name}.remc")), &bad).unwrap();
        for command in ["verify", "info", "unpack"] {
            let ran = run(&[command, &path(&format!("{name}.remc"))]);
            assert_eq!(
                ran.code, DAMAGED_OR_NOT_AN_ARCHIVE,
                "{name} {command}: {}",
                ran.stderr
            );
            assert!(ran.stderr.contains(message), "{name}: {}", ran.stderr);
        }
        assert!(!dir.join(name).exists(), "{name}");
    }

    let ignorable = [&archive[..], IGNORABLE_SECTION].concat();
    fs::write(path("ignorable.remc"), &ignorable).unwrap();
    assert_eq!(run(&["verify", &path("ignorable.remc")]).code, 0);
    let ran = run(&[
        "unpack",
        &path("ignorable.remc"),
        "-o",
        &path("ignorable.dem"),
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(fs::read(path("ignorable.dem")).unwrap(), replay);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn golden_archives_restore_to_the_sha256_recorded_beside_them() {
    let golden = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let Ok(entries) = fs::read_dir(&golden) else {
        return;
    };
    let mut names: Vec<PathBuf> = entries.map(|entry| entry.unwrap().path()).collect();
    names.sort();
    let with = |extension: &str| -> Vec<PathBuf> {
        names
            .iter()
            .filter(|path| path.extension().is_some_and(|e| e == extension))
            .map(|path| path.with_extension(""))
            .collect()
    };
    let archives = with("remc");
    assert_eq!(
        archives,
        with("sha256"),
        "every golden archive needs its sha256 and back"
    );
    for stem in archives {
        let archive = fs::read(stem.with_extension("remc")).unwrap();
        let recorded = fs::read_to_string(stem.with_extension("sha256")).unwrap();
        let restored = unpack(&archive).unwrap_or_else(|e| panic!("{}: {e}", stem.display()));
        assert_eq!(
            recorded.split_whitespace().next(),
            Some(remcoder::archive::hex(&Sha256::digest(&restored)).as_str()),
            "{}",
            stem.display()
        );
    }
}

fn listing(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn command_line_works_through_many_files_and_reports_each() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-many");
    fs::write(path("a.dem"), &replay).unwrap();
    fs::write(path("b.dem"), &replay).unwrap();
    fs::create_dir(path("folder")).unwrap();
    fs::create_dir(path("out")).unwrap();
    fs::write(path("out/b.dem.remc"), b"already here").unwrap();

    let ran = run(&[
        "pack",
        &path("a.dem"),
        &path("folder"),
        &path("missing.dem"),
        &path("b.dem"),
        "--out-dir",
        &path("out"),
        "--level",
        "raw",
    ]);
    assert_eq!(ran.code, FAILED, "{}", ran.stderr);
    assert!(ran.stderr.contains("no *.dem in"), "{}", ran.stderr);
    assert!(ran.stderr.contains("refusing to overwrite"));
    assert!(fs::read(path("out/a.dem.remc")).is_ok());
    assert!(
        ran.stdout.contains("3 replays")
            && ran.stdout.contains("1 packed")
            && ran.stdout.contains("2 failed"),
        "{}",
        ran.stdout
    );
    assert_eq!(ran.stderr.matches("error:").count(), 2, "{}", ran.stderr);
    assert_eq!(listing(&dir.join("out")), ["a.dem.remc", "b.dem.remc"]);
    assert_eq!(fs::read(path("out/b.dem.remc")).unwrap(), b"already here");
    assert_eq!(fs::read(path("a.dem")).unwrap(), replay);
    assert_eq!(fs::read(path("b.dem")).unwrap(), replay);

    let ran = run(&["pack", &path("b.dem"), "--out-dir", &path("out")]);
    assert_eq!(ran.code, OUTPUT_EXISTS, "{}", ran.stderr);

    fs::remove_file(path("out/b.dem.remc")).unwrap();
    let ran = run(&[
        "pack",
        &path("b.dem"),
        &path("missing.dem"),
        "--out-dir",
        &path("out"),
        "--json",
        "--level",
        "raw",
    ]);
    assert_eq!(ran.code, FAILED, "{}", ran.stderr);
    let mut lines: Vec<serde_json::Value> = ran
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    lines.sort_by_key(|line| line["input"].as_str().unwrap().to_owned());
    assert_eq!(lines.len(), 2, "{}", ran.stdout);
    assert_eq!(
        (&lines[0]["ok"], &lines[1]["ok"]),
        (&true.into(), &false.into())
    );
    assert_eq!(lines[1]["exit_code"], FAILED);
    assert!(
        ran.stderr.contains("2 replays")
            && ran.stderr.contains("1 packed")
            && ran.stderr.contains("1 failed"),
        "{}",
        ran.stderr
    );

    let mut bad = fs::read(path("out/a.dem.remc")).unwrap();
    let middle = bad.len() / 2;
    bad[middle] ^= 1;
    fs::write(path("bad.remc"), bad).unwrap();
    let ran = run(&[
        "unpack",
        &path("out/a.dem.remc"),
        &path("bad.remc"),
        &path("out/b.dem.remc"),
        "--out-dir",
        &path("restored"),
    ]);
    assert_eq!(ran.code, DAMAGED_OR_NOT_AN_ARCHIVE, "{}", ran.stderr);
    assert_eq!(listing(&dir.join("restored")), ["a.dem", "b.dem"]);
    assert_eq!(fs::read(path("restored/a.dem")).unwrap(), replay);
    let ran = run(&["verify", &path("out/a.dem.remc"), &path("out/b.dem.remc")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("2 archives") && ran.stdout.contains("2 restore exactly"));
    assert_eq!(
        run(&["verify", &path("out/a.dem.remc"), &path("bad.remc")]).code,
        DAMAGED_OR_NOT_AN_ARCHIVE
    );
    assert_eq!(
        run(&["info", &path("out/a.dem.remc"), &path("out/b.dem.remc")]).code,
        0
    );

    let ran = run(&[
        "pack",
        &path("a.dem"),
        &path("b.dem"),
        "-o",
        &path("x.remc"),
    ]);
    assert_eq!(ran.code, USAGE_ERROR, "{}", ran.stderr);
    assert!(!dir.join("x.remc").exists());

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_folder_packed_several_at_once_gives_the_archives_and_counts_of_one_at_a_time() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-jobs");
    fs::create_dir(path("folder")).unwrap();
    let names = ["a", "b", "c", "d", "e"];
    for (cut, name) in (1..).zip(names) {
        let file = &replay[..replay.len() * cut / names.len()];
        fs::write(path(&format!("folder/{name}.dem")), file).unwrap();
    }
    let pack_folder = |jobs: &str| {
        let out = format!("out-{jobs}");
        let ran = run(&[
            "pack",
            &path("folder"),
            "--out-dir",
            &path(&out),
            "--jobs",
            jobs,
            "--threads",
            "2",
            "--json",
        ]);
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        assert!(
            ran.stderr.contains("5 replays") && ran.stderr.contains("5 packed"),
            "{}",
            ran.stderr
        );
        let mut reports: Vec<[String; 3]> = json_lines_by_input(&ran.stdout)
            .iter()
            .map(|line| ["input", "archive_bytes", "sha256"].map(|key| line[key].to_string()))
            .collect();
        reports.sort();
        let archives: Vec<Vec<u8>> = names
            .iter()
            .map(|name| fs::read(path(&format!("{out}/{name}.dem.remc"))).unwrap())
            .collect();
        (reports, archives)
    };
    let one_at_a_time = pack_folder("1");
    assert_eq!(one_at_a_time.0.len(), names.len());
    assert_eq!(pack_folder("3"), one_at_a_time);

    let mut files: Vec<String> = names
        .iter()
        .map(|name| path(&format!("folder/{name}.dem")))
        .collect();
    files.insert(2, path("missing.dem"));
    let mut arguments: Vec<&str> = vec!["pack"];
    arguments.extend(files.iter().map(String::as_str));
    let failing = path("failing");
    arguments.extend(["--out-dir", &failing, "--jobs", "3", "--json"]);
    let ran = run(&arguments);
    assert_eq!(ran.code, FAILED, "{}", ran.stderr);
    let lines = json_lines_by_input(&ran.stdout);
    assert_eq!(lines.len(), files.len(), "{}", ran.stdout);
    assert_eq!(
        lines.iter().filter(|line| line["ok"] == true).count(),
        names.len()
    );
    assert!(
        ran.stderr.contains("6 replays")
            && ran.stderr.contains("5 packed")
            && ran.stderr.contains("1 failed"),
        "{}",
        ran.stderr
    );
    let packed: Vec<Vec<u8>> = names
        .iter()
        .map(|name| fs::read(dir.join("failing").join(format!("{name}.dem.remc"))).unwrap())
        .collect();
    assert_eq!(packed, one_at_a_time.1);

    let ran = run(&arguments);
    assert_eq!(ran.code, FAILED, "{}", ran.stderr);
    let inputs: Vec<String> = json_lines(&ran.stdout)
        .iter()
        .map(|line| line["input"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        inputs, files,
        "files that need no work report in input order"
    );

    let ran = run(&["pack", &path("folder"), "--jobs", "0"]);
    assert_eq!(ran.code, USAGE_ERROR, "{}", ran.stderr);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_folder_verified_or_unpacked_several_at_once_gives_the_results_of_one_at_a_time() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-restore-jobs");
    fs::create_dir(path("folder")).unwrap();
    let names = ["a", "b", "c", "d", "e"];
    let file_of = |at: usize| &replay[..replay.len() * (at + 1) / names.len()];
    for (at, name) in names.iter().enumerate() {
        fs::write(path(&format!("folder/{name}.dem")), file_of(at)).unwrap();
    }
    let ran = run(&["pack", &path("folder"), "--out-dir", &path("archives")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);

    let archives = path("archives");
    let verify_folder = |jobs: &[&str]| {
        let ran = run(&[&["verify", &archives, "--threads", "3", "--json"], jobs].concat());
        (ran.code, json_lines_by_input(&ran.stdout), ran.stderr)
    };
    let unpack_folder = |jobs: &[&str]| {
        let restored = path("restored");
        let _ = fs::remove_dir_all(&restored);
        let mut arguments = vec!["unpack", &archives, "--out-dir", &restored];
        arguments.extend(["--threads", "3", "--json"]);
        arguments.extend(jobs);
        let ran = run(&arguments);
        (ran.code, json_lines_by_input(&ran.stdout), ran.stderr)
    };
    let one_at_a_time: &[&str] = &["--jobs", "1"];
    let several_at_once: [&[&str]; 2] = [&["--jobs", "3"], &[]];
    let assert_restored = |line: &serde_json::Value, at: usize| {
        assert_eq!(line["ok"], true, "{line}");
        assert_eq!(line["restored_bytes"], file_of(at).len());
        let sha256 = remcoder::archive::hex(&Sha256::digest(file_of(at)));
        assert_eq!(line["sha256"], sha256);
    };
    let assert_files_restored = |expected: &[usize]| {
        let restored: Vec<String> = expected
            .iter()
            .map(|&at| format!("{}.dem", names[at]))
            .collect();
        assert_eq!(listing(&dir.join("restored")), restored);
        for &at in expected {
            let file = fs::read(path(&format!("restored/{}.dem", names[at]))).unwrap();
            assert_eq!(file, file_of(at));
        }
    };

    let (code, verified, _) = verify_folder(one_at_a_time);
    assert_eq!((code, verified.len()), (0, names.len()));
    let (code, unpacked, _) = unpack_folder(one_at_a_time);
    assert_eq!((code, unpacked.len()), (0, names.len()));
    for at in 0..names.len() {
        assert_restored(&verified[at], at);
        assert_restored(&unpacked[at], at);
    }
    for jobs in several_at_once {
        let (code, lines, stderr) = verify_folder(jobs);
        assert_eq!((code, &lines), (0, &verified), "{stderr}");
        assert!(stderr.contains("5 restore exactly"), "{stderr}");
        let (code, lines, stderr) = unpack_folder(jobs);
        assert_eq!((code, &lines), (0, &unpacked), "{stderr}");
        assert!(stderr.contains("5 restored"), "{stderr}");
        assert_files_restored(&[0, 1, 2, 3, 4]);
    }

    let damaged_at = 2;
    let damaged = path("archives/c.dem.remc");
    let mut bytes = fs::read(&damaged).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&damaged, bytes).unwrap();
    let (code, verified, _) = verify_folder(one_at_a_time);
    assert_eq!(code, DAMAGED_OR_NOT_AN_ARCHIVE);
    let (code, unpacked, _) = unpack_folder(one_at_a_time);
    assert_eq!(code, DAMAGED_OR_NOT_AN_ARCHIVE);
    for lines in [&verified, &unpacked] {
        assert_eq!(lines.len(), names.len());
        for (at, line) in lines.iter().enumerate() {
            if at == damaged_at {
                assert_eq!(line["ok"], false, "{line}");
                assert_eq!(line["exit_code"], DAMAGED_OR_NOT_AN_ARCHIVE);
            } else {
                assert_restored(line, at);
            }
        }
    }
    for jobs in several_at_once {
        let (code, lines, stderr) = verify_folder(jobs);
        assert_eq!((code, &lines), (DAMAGED_OR_NOT_AN_ARCHIVE, &verified));
        assert!(
            stderr.contains("4 restore exactly") && stderr.contains("1 failed"),
            "{stderr}"
        );
        let (code, lines, stderr) = unpack_folder(jobs);
        assert_eq!((code, &lines), (DAMAGED_OR_NOT_AN_ARCHIVE, &unpacked));
        assert!(
            stderr.contains("4 restored") && stderr.contains("1 failed"),
            "{stderr}"
        );
        assert_files_restored(&[0, 1, 3, 4]);
    }

    let again = run(&[
        "unpack",
        &archives,
        "--out-dir",
        &path("restored"),
        "--json",
    ]);
    assert_eq!(again.code, DAMAGED_OR_NOT_AN_ARCHIVE, "{}", again.stderr);
    let inputs: Vec<String> = json_lines(&again.stdout)
        .iter()
        .map(|line| line["input"].as_str().unwrap().to_owned())
        .collect();
    let skipped_in_input_order_then_the_one_with_work =
        ["a", "b", "d", "e", "c"].map(|name| path(&format!("archives/{name}.dem.remc")));
    assert_eq!(inputs, skipped_in_input_order_then_the_one_with_work);

    for command in ["verify", "unpack"] {
        let ran = run(&[command, &archives, "--jobs", "0"]);
        assert_eq!(ran.code, USAGE_ERROR, "{}", ran.stderr);
    }
    fs::remove_dir_all(&dir).unwrap();
}

fn json_lines(stdout: &str) -> Vec<serde_json::Value> {
    stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn json_lines_by_input(stdout: &str) -> Vec<serde_json::Value> {
    let mut lines = json_lines(stdout);
    lines.sort_by_key(|line| line["input"].to_string());
    lines
}

#[test]
fn a_folder_stands_for_the_replays_or_archives_directly_in_it() {
    let (replay, _) = made_up_replay();
    let shorter = &replay[..replay.len() / 2];
    let (dir, path) = scratch("cli-folders");
    fs::create_dir_all(path("replays/deeper")).unwrap();
    fs::write(path("replays/b.dem"), &replay).unwrap();
    fs::write(path("replays/a.dem"), shorter).unwrap();
    fs::write(path("replays/c.dem.partial"), &replay).unwrap();
    fs::write(path("replays/notes.txt"), b"notes").unwrap();
    fs::write(path("replays/deeper/d.dem"), &replay).unwrap();
    let packed = [
        "a.dem",
        "a.dem.remc",
        "b.dem",
        "b.dem.remc",
        "c.dem.partial",
        "deeper",
        "notes.txt",
    ];

    let ran = run(&["pack", &path("replays"), "--level", "raw"]);
    assert_eq!((ran.code, ran.stderr.as_str()), (0, ""), "{}", ran.stdout);
    let mut names: Vec<&str> = ran
        .stdout
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter(|word| word.ends_with(".dem"))
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["a.dem", "b.dem"], "{}", ran.stdout);
    assert!(
        ran.stdout.contains("2 replays") && ran.stdout.contains("2 packed"),
        "{}",
        ran.stdout
    );
    assert_eq!(listing(&dir.join("replays")), packed);
    assert_eq!(listing(&dir.join("replays/deeper")), ["d.dem"]);
    let archive_of_a = fs::read(path("replays/a.dem.remc")).unwrap();

    let again = run(&["pack", &path("replays"), "--level", "raw"]);
    assert_eq!((again.code, again.stderr.as_str()), (0, ""));
    assert!(!again.stdout.contains("a.dem"), "{}", again.stdout);
    assert!(
        again.stdout.contains("2 already packed") && again.stdout.contains("Nothing new"),
        "{}",
        again.stdout
    );
    let again = run(&["pack", &path("replays"), "--details"]);
    let skipped = format!("already packed: {} exists", path("replays/a.dem.remc"));
    assert!(again.stdout.contains(&skipped), "{}", again.stdout);
    let as_json = run(&["pack", &path("replays"), "--json"]);
    assert_eq!(as_json.code, 0, "{}", as_json.stderr);
    let lines = json_lines(&as_json.stdout);
    assert_eq!(lines.len(), 2, "{}", as_json.stdout);
    for (line, name) in lines.iter().zip(["a.dem", "b.dem"]) {
        assert_eq!(line["input"], path(&format!("replays/{name}")));
        assert_eq!(
            (&line["ok"], &line["skipped"]),
            (&true.into(), &true.into())
        );
        assert_eq!(line["output"], path(&format!("replays/{name}.remc")));
    }
    assert!(
        as_json.stderr.contains("2 already packed"),
        "{}",
        as_json.stderr
    );
    assert_eq!(fs::read(path("replays/a.dem.remc")).unwrap(), archive_of_a);

    let named_on_the_command_line = run(&["pack", &path("replays/a.dem")]);
    assert_eq!(named_on_the_command_line.code, OUTPUT_EXISTS);

    let ran = run(&["unpack", &path("replays"), "--out-dir", &path("restored")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(listing(&dir.join("restored")), ["a.dem", "b.dem"]);
    assert_eq!(fs::read(path("restored/a.dem")).unwrap(), shorter);
    assert_eq!(fs::read(path("restored/b.dem")).unwrap(), replay);
    let originals_beside = run(&["unpack", &path("replays")]);
    assert_eq!(originals_beside.code, 0, "{}", originals_beside.stderr);
    assert!(
        originals_beside.stdout.contains("2 already restored"),
        "{}",
        originals_beside.stdout
    );
    let ran = run(&["verify", &path("replays")]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stdout.contains("2 restore exactly"), "{}", ran.stdout);
    let ran = run(&["info", &path("replays"), "--json"]);
    assert_eq!(json_lines(&ran.stdout).len(), 2, "{}", ran.stdout);

    fs::remove_file(path("replays/b.dem.remc")).unwrap();
    let bare = run(&[&path("replays")]);
    assert_eq!(bare.code, 0, "{}", bare.stderr);
    assert!(
        bare.stdout.contains("2 files")
            && bare.stdout.contains("1 done")
            && bare.stdout.contains("1 already packed"),
        "{}",
        bare.stdout
    );
    assert!(!bare.stdout.contains("exact"), "{}", bare.stdout);
    assert_eq!(listing(&dir.join("replays")), packed);
    assert_eq!(run(&["verify", &path("replays/b.dem.remc")]).code, 0);
    assert_eq!(run(&[&path("replays")]).code, 0);

    for (command, output) in [("pack", "x.remc"), ("unpack", "x.dem")] {
        let ran = run(&[command, &path("replays"), "-o", &path(output)]);
        assert_eq!(ran.code, USAGE_ERROR, "{command}");
        assert!(
            ran.stderr.contains("use --out-dir with a folder"),
            "{}",
            ran.stderr
        );
    }
    let empty = run(&["verify", &path("replays/deeper")]);
    assert_eq!(empty.code, 0, "{}", empty.stderr);
    assert!(empty.stderr.contains("no *.remc in"), "{}", empty.stderr);

    assert_eq!(fs::read(path("replays/c.dem.partial")).unwrap(), replay);
    assert_eq!(fs::read(path("replays/notes.txt")).unwrap(), b"notes");
    assert_eq!(listing(&dir.join("replays")), packed);
    assert_eq!(listing(&dir.join("replays/deeper")), ["d.dem"]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_input_is_removed_only_once_its_output_is_proven() {
    let (replay, _) = made_up_replay();
    let shorter = &replay[..replay.len() / 2];
    let (dir, path) = scratch("cli-remove");
    fs::create_dir(path("replays")).unwrap();
    fs::write(path("replays/a.dem"), shorter).unwrap();
    fs::write(path("replays/b.dem"), &replay).unwrap();
    fs::write(path("replays/b.dem.remc"), b"already here").unwrap();
    fs::write(path("replays/c.dem.partial"), &replay).unwrap();

    let ran = run(&[
        "pack",
        &path("replays"),
        "--remove-original",
        "--level",
        "raw",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(ran.stderr.matches("warning:").count(), 1, "{}", ran.stderr);
    assert!(
        ran.stderr
            .contains(&format!("readable by remcoder {WRITTEN_BY}"))
    );
    assert!(
        ran.stdout
            .contains(&format!("removed {}\n", path("replays/a.dem")))
    );
    assert!(
        ran.stdout.contains("2 replays")
            && ran.stdout.contains("1 packed")
            && ran.stdout.contains("1 already packed")
            && ran.stdout.contains("1 removed"),
        "{}",
        ran.stdout
    );
    assert_eq!(
        listing(&dir.join("replays")),
        ["a.dem.remc", "b.dem", "b.dem.remc", "c.dem.partial"]
    );
    assert_eq!(run(&["verify", &path("replays/a.dem.remc")]).code, 0);

    let ran = run(&[
        "unpack",
        &path("replays/a.dem.remc"),
        "--remove-archive",
        "--json",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let report: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(report["input_removed"], true);
    assert_eq!(fs::read(path("replays/a.dem")).unwrap(), shorter);
    assert!(!dir.join("replays/a.dem.remc").exists());

    fs::remove_file(path("replays/b.dem.remc")).unwrap();
    let ran = run(&[
        "pack",
        &path("replays/b.dem"),
        "--remove-original",
        "--json",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    let report: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(
        (&report["input_removed"], &report["verified"]),
        (&true.into(), &true.into())
    );
    let unpack_into_restored = [
        "unpack",
        &path("replays/b.dem.remc"),
        "-o",
        &path("restored/b.dem"),
        "--remove-archive",
    ];
    let into_a_missing_folder = run(&unpack_into_restored);
    assert_eq!(
        into_a_missing_folder.code, FAILED,
        "{}",
        into_a_missing_folder.stderr
    );
    assert!(dir.join("replays/b.dem.remc").exists());
    fs::create_dir(path("restored")).unwrap();
    let ran = run(&unpack_into_restored);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(fs::read(path("restored/b.dem")).unwrap(), replay);
    assert_eq!(listing(&dir.join("replays")), ["a.dem", "c.dem.partial"]);

    assert_eq!(
        run(&["pack", &path("replays/a.dem"), "-o", &path("a.remc")]).code,
        0
    );
    let mut damaged = fs::read(path("a.remc")).unwrap();
    let middle = damaged.len() / 2;
    damaged[middle] ^= 1;
    fs::write(path("damaged.remc"), &damaged).unwrap();
    let ran = run(&[
        "unpack",
        &path("damaged.remc"),
        "--remove-archive",
        "--json",
    ]);
    assert_eq!(ran.code, DAMAGED_OR_NOT_AN_ARCHIVE, "{}", ran.stderr);
    let report: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(
        (&report["ok"], &report["input_removed"]),
        (&false.into(), &false.into())
    );
    assert_eq!(fs::read(path("damaged.remc")).unwrap(), damaged);

    let refused: [&[&str]; 4] = [
        &["pack", "-", "-o", &path("x.remc"), "--remove-original"],
        &[
            "pack",
            &path("replays/a.dem"),
            "-o",
            "-",
            "--remove-original",
        ],
        &["unpack", "-", "-o", &path("x.dem"), "--remove-archive"],
        &[&path("replays/a.dem"), "--remove-original"],
    ];
    for args in refused {
        let ran = run_reading(&path("a.remc"), args);
        assert_eq!(ran.code, USAGE_ERROR, "{args:?}: {}", ran.stderr);
    }
    assert_eq!(fs::read(path("replays/a.dem")).unwrap(), shorter);
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn an_input_that_cannot_be_removed_is_kept_with_a_warning_and_exit_1() {
    use std::os::unix::fs::PermissionsExt;
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-remove-denied");
    fs::create_dir(path("locked")).unwrap();
    fs::write(path("locked/match.dem"), &replay).unwrap();
    fs::set_permissions(path("locked"), fs::Permissions::from_mode(0o555)).unwrap();
    let permissions_hold = File::create(path("locked/probe")).is_err();
    if permissions_hold {
        let ran = run(&[
            "pack",
            &path("locked/match.dem"),
            "--out-dir",
            &path("out"),
            "--remove-original",
            "--level",
            "raw",
            "--json",
        ]);
        assert_eq!(ran.code, FAILED, "{}", ran.stderr);
        assert!(
            ran.stderr.contains("was kept, removing it failed"),
            "{}",
            ran.stderr
        );
        let report: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
        assert_eq!(
            (&report["ok"], &report["input_removed"]),
            (&true.into(), &false.into())
        );
        assert!(report["removal_error"].is_string());
        assert_eq!(fs::read(path("locked/match.dem")).unwrap(), replay);
        assert_eq!(run(&["verify", &path("out/match.dem.remc")]).code, 0);
    } else {
        eprintln!("skipped: permissions do not hold for this user");
    }
    fs::set_permissions(path("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

fn run_at_home(home: &str, args: &[&str]) -> Ran {
    let out = Command::new(env!("CARGO_BIN_EXE_remcoder"))
        .args(args)
        .env("HOME", home)
        .output()
        .unwrap();
    Ran {
        code: out.status.code().unwrap(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_game_folder_flag_finds_the_replays_folder_through_steam() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-steam");
    let steam = dir.join("home/.local/share/Steam");
    let library = dir.join("games");
    let replays = library.join("steamapps/common/Deadlock/game/citadel/replays");
    fs::create_dir_all(steam.join("steamapps")).unwrap();
    fs::create_dir_all(&replays).unwrap();
    let vdf = format!(
        "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
        steam.display(),
        library.display()
    );
    fs::write(steam.join("steamapps/libraryfolders.vdf"), vdf).unwrap();
    fs::write(library.join("steamapps/appmanifest_1422450.acf"), "").unwrap();
    fs::write(replays.join("match.dem"), &replay).unwrap();
    fs::write(replays.join("next.dem.partial"), &replay).unwrap();
    let home = path("home");
    let found = format!("Deadlock replays: {}\n", replays.display());

    let ran = run_at_home(&home, &["pack", "--game-folder", "--level", "raw"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert!(ran.stderr.starts_with(&found), "{}", ran.stderr);
    assert!(replays.join("match.dem.remc").is_file());
    let again = run_at_home(&home, &["pack", "--game-folder"]);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert!(
        again.stdout.contains("1 replay") && again.stdout.contains("1 already packed"),
        "{}",
        again.stdout
    );
    for command in ["verify", "info", "unpack"] {
        let ran = run_at_home(&home, &[command, "--game-folder", "--json"]);
        assert_eq!(ran.code, 0, "{command}: {}", ran.stderr);
        assert_eq!(
            json_lines(&ran.stdout).len(),
            1,
            "{command}: {}",
            ran.stdout
        );
    }
    let named_too = run_at_home(&home, &["verify", "--game-folder", &path("games")]);
    assert_eq!(named_too.code, USAGE_ERROR, "{}", named_too.stderr);
    let one_output = run_at_home(&home, &["pack", "--game-folder", "-o", &path("x.remc")]);
    assert_eq!(one_output.code, USAGE_ERROR, "{}", one_output.stderr);
    assert!(!found.is_empty() && !dir.join("x.remc").exists());

    fs::create_dir(path("empty")).unwrap();
    let not_found = run_at_home(&path("empty"), &["verify", "--game-folder"]);
    assert_eq!(not_found.code, FAILED, "{}", not_found.stderr);
    assert!(
        not_found
            .stderr
            .contains("the Deadlock replays folder was not found. Looked for:"),
        "{}",
        not_found.stderr
    );
    for steam_folder in [
        ".local/share/Steam",
        ".steam/steam",
        ".var/app/com.valvesoftware.Steam/.local/share/Steam",
    ] {
        let vdf = format!(
            "{}/{steam_folder}/steamapps/libraryfolders.vdf",
            path("empty")
        );
        assert!(
            not_found.stderr.contains(&vdf),
            "{vdf} in {}",
            not_found.stderr
        );
    }
    let no_arguments_off_a_terminal = run_at_home(&home, &[]);
    assert_eq!(no_arguments_off_a_terminal.code, USAGE_ERROR);
    assert!(no_arguments_off_a_terminal.stderr.contains("Usage"));
    assert_eq!(
        listing(&replays),
        ["match.dem", "match.dem.remc", "next.dem.partial"]
    );
    fs::remove_dir_all(&dir).unwrap();
}

struct RanWithData {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

fn run_reading(standard_input: &str, args: &[&str]) -> RanWithData {
    let out = Command::new(env!("CARGO_BIN_EXE_remcoder"))
        .args(args)
        .stdin(File::open(standard_input).unwrap())
        .output()
        .unwrap();
    RanWithData {
        code: out.status.code().unwrap(),
        stdout: out.stdout,
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

#[test]
fn a_dash_reads_standard_input_and_writes_standard_output() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-pipes");
    fs::write(path("match.dem"), &replay).unwrap();
    assert_eq!(run(&["pack", &path("match.dem"), "--level", "raw"]).code, 0);
    let by_file = fs::read(path("match.dem.remc")).unwrap();
    let raw = ["--level", "raw"];

    let piped = run_reading(
        &path("match.dem"),
        &["pack", "-", "-o", "-", raw[0], raw[1]],
    );
    assert_eq!(piped.code, 0, "{}", piped.stderr);
    assert!(
        piped.stdout == by_file,
        "the archive through the pipe differs"
    );
    assert!(
        piped.stderr.contains("standard input") && !piped.stderr.contains("exact"),
        "{}",
        piped.stderr
    );
    let without_output = run_reading(&path("match.dem"), &["pack", "-", raw[0], raw[1]]);
    assert!(without_output.code == 0 && without_output.stdout == by_file);
    let file_to_pipe = run_reading(
        &path("match.dem"),
        &["pack", &path("match.dem"), "-o", "-", raw[0], raw[1]],
    );
    assert!(file_to_pipe.code == 0 && file_to_pipe.stdout == by_file);
    let pipe_to_file = run_reading(
        &path("match.dem"),
        &[
            "pack",
            "-",
            "-o",
            &path("piped.remc"),
            "--json",
            raw[0],
            raw[1],
        ],
    );
    assert_eq!(pipe_to_file.code, 0, "{}", pipe_to_file.stderr);
    assert_eq!(fs::read(path("piped.remc")).unwrap(), by_file);
    let report: serde_json::Value = serde_json::from_slice(&pipe_to_file.stdout).unwrap();
    assert_eq!(
        (&report["input"], &report["output"]),
        (&"-".into(), &path("piped.remc").into())
    );

    let restored = run_reading(&path("match.dem.remc"), &["unpack", "-", "-o", "-"]);
    assert_eq!(restored.code, 0, "{}", restored.stderr);
    assert!(
        restored.stdout == replay,
        "the replay through the pipe differs"
    );
    assert!(restored.stderr.contains("exact"), "{}", restored.stderr);
    let without_output = run_reading(&path("match.dem.remc"), &["unpack", "-"]);
    assert!(without_output.code == 0 && without_output.stdout == replay);
    let to_file = run_reading(
        &path("match.dem.remc"),
        &["unpack", "-", "-o", &path("r.dem")],
    );
    assert_eq!(to_file.code, 0, "{}", to_file.stderr);
    assert_eq!(fs::read(path("r.dem")).unwrap(), replay);
    let verified = run_reading(&path("match.dem.remc"), &["verify", "-"]);
    assert_eq!(verified.code, 0, "{}", verified.stderr);
    assert!(String::from_utf8_lossy(&verified.stdout).contains("restores exactly"));
    let info = run_reading(&path("match.dem.remc"), &["info", "-", "--json"]);
    let info: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(
        (&info["input"], &info["level"]),
        (&"-".into(), &"raw".into())
    );
    let not_an_archive = run_reading(&path("match.dem"), &["verify", "-"]);
    assert_eq!(not_an_archive.code, DAMAGED_OR_NOT_AN_ARCHIVE);

    let pack = Command::new(env!("CARGO_BIN_EXE_remcoder"))
        .args(["pack", "-", "-o", "-", raw[0], raw[1]])
        .stdin(File::open(path("match.dem")).unwrap())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut pack = pack.unwrap();
    let unpack = Command::new(env!("CARGO_BIN_EXE_remcoder"))
        .args(["unpack", "-", "-o", "-"])
        .stdin(pack.stdout.take().unwrap())
        .output()
        .unwrap();
    assert!(pack.wait().unwrap().success());
    assert!(unpack.status.success() && unpack.stdout == replay);

    fs::create_dir(path("folder")).unwrap();
    let refused: [&[&str]; 8] = [
        &["pack", "-", "-"],
        &["pack", "-", &path("folder")],
        &["pack", "-", "--out-dir", &path("out")],
        &["pack", "-", "-o", "-", "--json"],
        &["pack", &path("match.dem"), "-o", "-", "--json"],
        &["unpack", "-", "--json"],
        &["verify", "-", "-"],
        &["-"],
    ];
    for args in refused {
        let ran = run_reading(&path("match.dem"), args);
        assert_eq!(ran.code, USAGE_ERROR, "{args:?}: {}", ran.stderr);
        assert!(ran.stdout.is_empty(), "{args:?}");
    }
    assert_eq!(
        listing(&dir),
        [
            "folder",
            "match.dem",
            "match.dem.remc",
            "piped.remc",
            "r.dem"
        ]
    );
    fs::remove_dir_all(&dir).unwrap();
}

fn run_with_standard_output_already_closed(args: &[&str]) -> Ran {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_remcoder"))
        .args(args)
        .stdout(writer)
        .output()
        .unwrap();
    Ran {
        code: out.status.code().unwrap(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

#[test]
fn every_command_exits_quietly_when_standard_output_closes() {
    let (replay, _) = made_up_replay();
    let (_dir, path) = scratch("closed-output");
    fs::write(path("match.dem"), &replay).unwrap();
    let packed = run_with_standard_output_already_closed(&["pack", &path("match.dem")]);
    assert_eq!((packed.code, packed.stderr.as_str()), (0, ""));
    assert!(fs::read(path("match.dem.remc")).is_ok());
    let archive = path("match.dem.remc");
    let commands: [&[&str]; 9] = [
        &["info", &archive],
        &["info", &archive, "--json"],
        &["info", &archive, &archive],
        &["verify", &archive],
        &["unpack", &archive, "-o", &path("restored.dem")],
        &["completions", "bash"],
        &["man"],
        &["--help"],
        &["pack", "--help"],
    ];
    for args in commands {
        let ran = run_with_standard_output_already_closed(args);
        assert_eq!((ran.code, ran.stderr.as_str()), (0, ""), "{args:?}");
    }
}

const COLOUR_AND_LOCALE: [&str; 6] = [
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "LC_ALL",
    "LC_CTYPE",
    "LANG",
];

type Environment<'a> = &'a [(&'a str, &'a str)];

fn run_in(environment: Environment, args: &[&str]) -> Ran {
    let mut command = Command::new(env!("CARGO_BIN_EXE_remcoder"));
    command.args(args);
    for name in COLOUR_AND_LOCALE {
        command.env_remove(name);
    }
    let out = command.envs(environment.iter().copied()).output().unwrap();
    Ran {
        code: out.status.code().unwrap(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

fn coloured(ran: &Ran) -> bool {
    const ESCAPE: char = '\u{1b}';
    ran.stdout.contains(ESCAPE) || ran.stderr.contains(ESCAPE)
}

#[test]
fn colour_appears_only_on_a_terminal_or_when_asked_and_no_color_wins_over_auto() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-colour");
    fs::write(path("match.dem"), &replay[..replay.len() / 4]).unwrap();
    let cases: [(Environment, &[&str], bool); 7] = [
        (&[], &[], false),
        (&[], &["--color", "never"], false),
        (&[], &["--color", "auto"], false),
        (&[], &["--color", "always"], true),
        (&[("CLICOLOR_FORCE", "1")], &[], true),
        (&[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")], &[], false),
        (&[("NO_COLOR", "1")], &["--color=always"], true),
    ];
    for (number, (environment, colour, expected)) in cases.into_iter().enumerate() {
        let (replay, archive) = (path("match.dem"), path(&format!("{number}.remc")));
        let args = [&["pack", &replay, "-o", &archive, "--level", "raw"], colour].concat();
        let packed = run_in(environment, &args);
        assert_eq!(packed.code, 0, "{args:?}: {}", packed.stderr);
        assert_eq!(coloured(&packed), expected, "{environment:?} {args:?}");
        let refused = run_in(environment, &args);
        assert_eq!(refused.code, OUTPUT_EXISTS);
        assert_eq!(coloured(&refused), expected, "{environment:?} {args:?}");
        let help = [&["pack", "--help"], colour].concat();
        assert_eq!(coloured(&run_in(environment, &help)), expected, "{help:?}");
    }
    let after_the_command = run_in(&[], &["verify", &path("0.remc"), "--color", "always"]);
    assert_eq!(after_the_command.code, 0, "{}", after_the_command.stderr);
    assert!(coloured(&after_the_command));
    let before_the_command = run_in(&[], &["--color", "always", "verify", &path("0.remc")]);
    assert_eq!(before_the_command.code, USAGE_ERROR);
    assert!(before_the_command.stderr.contains("after the command"));
    let json = run_in(
        &[("CLICOLOR_FORCE", "1")],
        &["info", &path("0.remc"), "--json", "--color", "always"],
    );
    assert!(!json.stdout.contains('\u{1b}'), "{}", json.stdout);
    serde_json::from_str::<serde_json::Value>(&json.stdout).unwrap();
    let wrong = run_in(&[], &["verify", &path("0.remc"), "--color", "sometimes"]);
    assert_eq!(wrong.code, USAGE_ERROR);
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn symbols_fall_back_to_ascii_when_the_locale_is_not_utf8() {
    let (replay, _) = made_up_replay();
    let (dir, path) = scratch("cli-ascii");
    fs::create_dir(path("replays")).unwrap();
    for name in ["a.dem", "b.dem"] {
        fs::write(
            path(&format!("replays/{name}")),
            &replay[..replay.len() / 4],
        )
        .unwrap();
    }
    let ascii = run_in(
        &[("LC_ALL", "C"), ("LANG", "en_US.UTF-8")],
        &["pack", &path("replays"), "--level", "raw", "--jobs", "1"],
    );
    assert_eq!(ascii.code, 0, "{}", ascii.stderr);
    assert!(ascii.stdout.is_ascii(), "{}", ascii.stdout);
    assert!(ascii.stdout.starts_with("+ a.dem"), "{}", ascii.stdout);
    assert!(ascii.stdout.contains(" -> "), "{}", ascii.stdout);
    let help = run_in(&[], &["--help"]);
    assert!(help.stdout.is_ascii());
    for name in ["a.dem", "b.dem"] {
        fs::remove_file(path(&format!("replays/{name}.remc"))).unwrap();
    }
    let unicode = run_in(
        &[("LANG", "en_US.UTF-8")],
        &["pack", &path("replays"), "--level", "raw", "--jobs", "1"],
    );
    assert_eq!(unicode.code, 0, "{}", unicode.stderr);
    assert!(unicode.stdout.starts_with("✓ a.dem"), "{}", unicode.stdout);
    assert!(unicode.stdout.contains(" → "), "{}", unicode.stdout);
    let help = run_in(&[("LC_CTYPE", "C.UTF-8")], &["--help"]);
    assert!(help.stdout.contains("✓ done"), "{}", help.stdout);
    fs::remove_dir_all(&dir).unwrap();
}
