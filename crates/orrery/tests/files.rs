//! Files Orrery reads that Moonraker doesn't (UFP, binary G-code, sliced 3MF), what
//! `file_info` tells clients about each file, and what the file watcher announces.
//! See docs/design/2026-11-27-file-tools.md and docs/design/2026-11-27-file-info.md.

use std::time::Duration;

use orrery_testkit::{Orrery, Transport, WAIT, assert_error, assert_error_like, assert_includes, fixture};
use serde_json::json;

/// How long reading a file's metadata in the background may take.
const METADATA: Duration = Duration::from_secs(5);
/// How long the watcher may take to announce a file written to disk.
const WATCH: Duration = Duration::from_secs(10);

/// PrusaSlicer's binary G-code is kept as it was, and printed as text G-code. Moonraker can't
/// print a .bgcode file. Orrery keeps cube.bgcode, and its processor writes the G-code text
/// PrusaSlicer's own conversion writes, which Klipper prints and Orrery reads the
/// metadata and thumbnails from.
#[tokio::test]
async fn binary_gcode_is_kept_as_it_was_and_printed_as_text_gcode() {
    let orrery = Orrery::new().klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;
    let original = fixture("prusaslicer_cube.bgcode");
    let uploaded = orrery.upload("cube.bgcode", &original, json!({})).await.unwrap();
    assert_includes(&uploaded, json!({"item": {"path": "cube.bgcode", "root": "gcodes"}, "action": "create_file"}));
    let expected = json!({
        "filename": "cube.bgcode",
        "slicer": "PrusaSlicer",
        "slicer_version": "2.9.7",
        "layer_height": 0.3,
        "estimated_time": "$type:number",
        "filament_type": "PLA",
        // The two in the file, the QOI one saved as PNG, and a copy of the larger to fit in 32x32.
        "thumbnails": [
            {"width": 32, "height": 18, "size": "$type:number", "relative_path": ".thumbs/cube.bgcode-32x18.png"},
            {"width": 16, "height": 16, "size": "$type:number", "relative_path": ".thumbs/cube.bgcode-16x16.png"},
            {"width": 48, "height": 27, "size": "$type:number", "relative_path": ".thumbs/cube.bgcode-48x27.png"},
        ],
    });
    ws.call_until("server.files.metadata", json!({"filename": "cube.bgcode"}), expected, METADATA).await;

    // The G-code is text, saved as cube.gcode; the original is the binary file.
    assert_eq!(orrery.download("gcodes/cube.bgcode").await.filename.as_deref(), Some("cube.gcode"));
    let download = orrery.download("gcodes/cube.bgcode?content=original").await;
    assert_eq!((download.body, download.filename.as_deref()), (original.clone(), Some("cube.bgcode")));
    // Fluidd's editor Save sends text under the same name: refused, and the file is unchanged.
    assert_error_like(
        &orrery.upload("cube.bgcode", b"G28\n", json!({})).await,
        400,
        r"^cube.bgcode can't be replaced with what was sent: it isn't a binary gcode file\. The file is unchanged\.$",
    );
    assert_eq!(orrery.download("gcodes/cube.bgcode?content=original").await.body, original);

    ws.call_ok("printer.print.start", json!({"filename": "cube.bgcode"})).await;
    orrery
        .expect_klippy_request(
            json!({"method": "gcode/script", "params": {"script": "SDCARD_PRINT_FILE FILENAME=\".cache/cube.bgcode.gcode\""}}),
            WAIT,
        )
        .await;
}

/// Each file says whether Orrery prints it, as which format, and what a download gives.
/// file_info is on each file in metadata, in a change's item, and in listings that ask for it,
/// so a client doesn't go by the file's extension. The file's URL resolves against the API's
/// base URL, and each stream's against the file's; a stream's name is what content= takes,
/// thumbnails too.
#[tokio::test]
async fn each_file_says_whether_orrery_prints_it_as_which_format_and_what_a_download_gives() {
    let orrery = Orrery::new().start().await;
    let ws = orrery.client(Transport::Ws).await;
    // The upload's reply has the block, with the thumbnails already read.
    let uploaded = orrery.upload("cube.bgcode", &fixture("prusaslicer_cube.bgcode"), json!({})).await;
    assert_includes(
        &uploaded.unwrap(),
        json!({"item": {
            "path": "cube.bgcode",
            "file_info": {
                "printable": true,
                "format": "bgcode",
                "url": "server/files/gcodes/cube.bgcode",
                "content": [
                    {"kind": "gcode", "name": "gcode", "url": "?content=gcode"},
                    {"kind": "original", "name": "original", "url": "?content=original"},
                    {"kind": "thumbnail", "name": "thumbnail-32x18", "width": 32, "height": 18, "size": "$type:number", "url": "?content=thumbnail-32x18"},
                    {"kind": "thumbnail", "name": "thumbnail-16x16", "width": 16, "height": 16, "size": "$type:number", "url": "?content=thumbnail-16x16"},
                    {"kind": "thumbnail", "name": "thumbnail-48x27", "width": 48, "height": 27, "size": "$type:number", "url": "?content=thumbnail-48x27"},
                ],
            },
        }}),
    );
    let thumbnail = orrery.download("gcodes/cube.bgcode?content=thumbnail-48x27").await;
    assert_eq!(
        (thumbnail.content_type.as_str(), thumbnail.filename.as_deref()),
        ("image/png", Some("cube.bgcode-48x27.png"))
    );
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "cube.bgcode"})).await,
        json!({"file_info": {"printable": true, "format": "bgcode"}}),
    );

    // A name with a space and a folder: each part of the URL is percent-encoded.
    let spaced = orrery.upload("my cube.gcode", &fixture("plain.gcode"), json!({"path": "a b"})).await;
    assert_includes(
        &spaced.unwrap(),
        json!({"item": {"file_info": {
            "printable": true,
            "format": "gcode",
            "url": "server/files/gcodes/a%20b/my%20cube.gcode",
            "content": [{"name": "gcode", "url": "?content=gcode"}, {"name": "original"}],
        }}}),
    );
    // A .ufp is in Moonraker's G-code extensions, but its format is the ufp processor's.
    let ufp = orrery.upload("cube.ufp", &fixture("cura_cube.ufp"), json!({})).await;
    assert_includes(&ufp.unwrap(), json!({"item": {"file_info": {"printable": true, "format": "ufp"}}}));
    // A file Orrery can't print gives only itself, and content=gcode is refused.
    let notes = orrery.upload("notes.txt", b"hello\n", json!({})).await;
    assert_includes(
        &notes.unwrap(),
        json!({"item": {"file_info": {"printable": false, "format": "$absent", "content": [{"kind": "original", "name": "original"}]}}}),
    );
    assert_eq!(orrery.download("gcodes/notes.txt?content=gcode").await.status, 400);
    assert_eq!(orrery.download("gcodes/notes.txt").await.body, b"hello\n");

    // A binary G-code copied in that can't be read: not printable, with the reason, then and in
    // listings.
    std::fs::write(orrery.data_path().join("gcodes/broken.bgcode"), "G28\n").unwrap();
    let reason = "it isn't a binary gcode file";
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "create_file", "item": {"path": "broken.bgcode", "file_info": {"printable": false, "format": "bgcode", "reason": reason}}}]),
            WATCH,
        )
        .await;
    // Listings have it only when asked: in a long folder it's much of the reply.
    assert_includes(
        &ws.call_ok("server.files.get_directory", json!({"path": "gcodes", "extended": true, "file_info": true})).await,
        json!({"files": {"$contains": [{"filename": "broken.bgcode", "file_info": {"printable": false, "reason": reason, "content": [{"name": "original"}]}}]}}),
    );
    assert_includes(
        &ws.call_ok("server.files.get_directory", json!({"path": "gcodes", "extended": true})).await,
        json!({"files": {"$contains": [{"filename": "cube.bgcode", "estimated_time": "$type:number", "file_info": "$absent"}]}}),
    );
    assert_includes(
        &ws.call_ok("server.files.list", json!({"root": "gcodes", "file_info": true})).await,
        json!({"$contains": [{"path": "cube.bgcode", "file_info": {"printable": true, "format": "bgcode"}}]}),
    );
    assert_includes(
        &ws.call_ok("server.files.list", json!({"root": "gcodes"})).await,
        json!({"$contains": [{"path": "cube.bgcode", "file_info": "$absent"}]}),
    );
}

/// History and the job queue give file_info once for each file they name. A list that names
/// files, where one file can be named many times, has a file_info map keyed by the file's
/// name, next to the list. A file that isn't there any more is printable: false.
#[tokio::test]
async fn history_and_the_job_queue_give_file_info_once_for_each_file_they_name() {
    let orrery =
        Orrery::new().file("gcodes/a.gcode", "G28\n").file("gcodes/b.gcode", "G28\n").klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;
    assert_includes(
        &ws.call_ok("server.job_queue.pause", json!(null)).await,
        json!({"queued_jobs": [], "file_info": {"$exact": true}}),
    );
    assert_includes(
        &ws.call_ok("server.job_queue.post_job", json!({"filenames": ["a.gcode", "a.gcode", "b.gcode"]})).await,
        json!({
            "queued_jobs": [{"filename": "a.gcode"}, {"filename": "a.gcode"}, {"filename": "b.gcode"}],
            "file_info": {
                "$exact": true,
                "a.gcode": {"printable": true, "format": "gcode", "url": "server/files/gcodes/a.gcode"},
                "b.gcode": {"printable": true, "format": "gcode"},
            },
        }),
    );
    ws.rpc()
        .expect_notification(
            "notify_job_queue_changed",
            json!([{"action": "jobs_added", "file_info": {"a.gcode": {"printable": true}, "b.gcode": {"printable": true}}}]),
            WAIT,
        )
        .await;
    assert_includes(
        &ws.call_ok("server.job_queue.status", json!(null)).await,
        json!({"file_info": {"$exact": true, "a.gcode": {"printable": true}, "b.gcode": {"printable": true}}}),
    );

    // History: a print of a.gcode, which the notifications and the list carry.
    orrery.klippy_update(json!({"print_stats": {"state": "printing", "filename": "a.gcode"}}));
    ws.rpc()
        .expect_notification(
            "notify_history_changed",
            json!([{"action": "added", "job": {"filename": "a.gcode"}, "file_info": {"a.gcode": {"printable": true}}}]),
            WAIT,
        )
        .await;
    orrery.klippy_update(json!({"print_stats": {"state": "complete", "print_duration": 1.0, "total_duration": 1.0}}));
    // Until Orrery sees the print finish, a.gcode is in use and can't be deleted.
    ws.rpc()
        .expect_notification(
            "notify_history_changed",
            json!([{"action": "finished", "job": {"filename": "a.gcode"}}]),
            WAIT,
        )
        .await;
    let history = ws.call_ok("server.history.list", json!(null)).await;
    assert_includes(
        &history,
        json!({"jobs": [{"filename": "a.gcode"}], "file_info": {"$exact": true, "a.gcode": {"printable": true, "format": "gcode"}}}),
    );
    let job = history["jobs"][0]["job_id"].clone();

    // Once the file is gone, history says so.
    ws.call_ok("server.files.delete_file", json!({"path": "gcodes/a.gcode"})).await;
    assert_includes(
        &ws.call_ok("server.history.get_job", json!({"uid": job})).await,
        json!({
            "job": {"filename": "a.gcode", "exists": false},
            "file_info": {"a.gcode": {"$exact": true, "printable": false, "reason": "the file doesn't exist any more"}},
        }),
    );
}

/// A sliced 3MF file is kept as it was, and printed from its plate's G-code. OrcaSlicer and
/// BambuStudio export a sliced plate as a .gcode.3mf: a zip with the plate's G-code and
/// pictures. Moonraker can't print one. Orrery keeps cube.gcode.3mf, reads the plate's G-code
/// for the metadata, and shows the plate's pictures as the thumbnails, not the ones in the
/// G-code.
#[tokio::test]
async fn a_sliced_3mf_file_is_kept_as_it_was_and_printed_from_its_plates_gcode() {
    let orrery = Orrery::new().klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;
    let original = fixture("orca_cube.gcode.3mf");
    let uploaded = orrery.upload("cube.gcode.3mf", &original, json!({})).await;
    assert_includes(
        &uploaded.unwrap(),
        json!({"item": {"path": "cube.gcode.3mf", "root": "gcodes"}, "action": "create_file"}),
    );
    let expected = json!({
        "filename": "cube.gcode.3mf",
        "slicer": "OrcaSlicer",
        "slicer_version": "2.2.0",
        "layer_height": 0.2,
        "estimated_time": 930,
        "filament_type": "PLA",
        "thumbnails": [
            {"width": 32, "height": 32, "size": "$type:number", "relative_path": ".thumbs/cube.gcode.3mf-32x32.png"},
            {"width": 64, "height": 64, "size": "$type:number", "relative_path": ".thumbs/cube.gcode.3mf-64x64.png"},
            {"width": 256, "height": 256, "size": "$type:number", "relative_path": ".thumbs/cube.gcode.3mf-256x256.png"},
        ],
    });
    ws.call_until("server.files.metadata", json!({"filename": "cube.gcode.3mf"}), expected, METADATA).await;
    let gcode = orrery.download("gcodes/cube.gcode.3mf").await;
    assert_eq!((gcode.body, gcode.filename.as_deref()), (fixture("orca_cube.gcode"), Some("cube.gcode")));
    let download = orrery.download("gcodes/cube.gcode.3mf?content=original").await;
    assert_eq!((download.body, download.filename.as_deref()), (original.clone(), Some("cube.gcode.3mf")));

    // Fluidd's editor shows the G-code, and its Save uploads that text under the file's name.
    // It's refused, and the 3MF file is unchanged.
    assert_error_like(
        &orrery.upload("cube.gcode.3mf", b"G28\n", json!({})).await,
        400,
        r"^cube.gcode.3mf can't be replaced with what was sent: .*The file is unchanged\.$",
    );
    assert_eq!(orrery.download("gcodes/cube.gcode.3mf?content=original").await.body, original);
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "cube.gcode.3mf"})).await,
        json!({"slicer": "OrcaSlicer"}),
    );
    assert_includes(
        &ws.call_ok("server.files.list", json!({"root": "gcodes"})).await,
        json!([{"path": "cube.gcode.3mf"}]),
    );
    // The G-code cache isn't listed: no client can read it.
    assert_includes(
        &ws.call_ok("server.files.get_directory", json!({"path": "gcodes", "extended": true})).await,
        json!({
            "dirs": {"$excludes": [{"dirname": ".cache"}]},
            "files": {"$contains": [{"filename": "cube.gcode.3mf", "thumbnails": "$type:array"}]},
        }),
    );

    ws.call_ok("printer.print.start", json!({"filename": "cube.gcode.3mf"})).await;
    orrery
        .expect_klippy_request(
            json!({"method": "gcode/script", "params": {"script": "SDCARD_PRINT_FILE FILENAME=\".cache/cube.gcode.3mf.gcode\""}}),
            WAIT,
        )
        .await;
}

/// A UFP file is kept as it was, and printed from its G-code. Cura sends UFP files: zips with
/// the G-code and a picture. Moonraker unpacks one into a G-code file and removes it. Orrery
/// keeps cube.ufp, and Klipper prints its G-code from the cache, .cache/cube.ufp.gcode, under
/// the file's own name. See ufp-kept in docs/regressions.md.
#[tokio::test]
async fn a_ufp_file_is_kept_as_it_was_and_printed_from_its_gcode() {
    let orrery = Orrery::new().klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;
    let original = fixture("cura_cube.ufp");
    let uploaded = orrery.upload("cube.ufp", &original, json!({})).await;
    assert_includes(
        &uploaded.unwrap(),
        json!({"item": {"path": "cube.ufp", "root": "gcodes"}, "action": "create_file", "print_started": false, "print_queued": false}),
    );
    let expected = json!({
        "filename": "cube.ufp",
        "slicer": "Cura",
        "slicer_version": "5.6.0",
        "layer_height": 0.2,
        "object_height": 2.0,
        "estimated_time": 930,
        "first_layer_bed_temp": 60,
        "first_layer_extr_temp": 215,
        "thumbnails": [
            {"width": 32, "height": 24, "size": "$type:number", "relative_path": ".thumbs/cube.ufp-32x24.png"},
            {"width": 64, "height": 48, "size": "$type:number", "relative_path": ".thumbs/cube.ufp-64x48.png"},
        ],
    });
    ws.call_until("server.files.metadata", json!({"filename": "cube.ufp"}), expected, METADATA).await;
    assert_eq!(orrery.download("gcodes/.thumbs/cube.ufp-64x48.png").await.status, 200);

    // A download gives the G-code, unless it asks for the file as it was. The G-code is saved as
    // cube.gcode, since programs go by the extension.
    for path in ["gcodes/cube.ufp", "gcodes/cube.ufp?content=gcode"] {
        let gcode = orrery.download(path).await;
        assert_eq!((gcode.body, gcode.filename.as_deref()), (fixture("cura_cube.gcode"), Some("cube.gcode")), "{path}");
    }
    let download = orrery.download("gcodes/cube.ufp?content=original").await;
    assert_eq!((download.body, download.filename.as_deref()), (original, Some("cube.ufp")));
    assert_eq!(orrery.download("gcodes/cube.ufp?content=picture").await.status, 400);
    // Clients reach the cache only through the file it's for.
    assert_eq!(orrery.download("gcodes/.cache/cube.ufp.gcode").await.status, 403);
    assert_includes(&ws.call_ok("server.files.list", json!({"root": "gcodes"})).await, json!([{"path": "cube.ufp"}]));

    // Klipper prints the cached G-code, and reports it under the file's name.
    ws.call_ok("printer.print.start", json!({"filename": "cube.ufp"})).await;
    orrery
        .expect_klippy_request(
            json!({"method": "gcode/script", "params": {"script": "SDCARD_PRINT_FILE FILENAME=\".cache/cube.ufp.gcode\""}}),
            WAIT,
        )
        .await;
    orrery.klippy_update(json!({"print_stats": {"state": "printing", "filename": ".cache/cube.ufp.gcode"}}));
    ws.call_until(
        "printer.objects.query",
        json!({"objects": {"print_stats": ["filename"]}}),
        json!({"status": {"print_stats": {"filename": "cube.ufp"}}}),
        Duration::from_secs(2),
    )
    .await;

    // One copied in is read too, and announced as it is.
    std::fs::write(orrery.data_path().join("gcodes/copied.ufp"), fixture("cura_cube.ufp")).unwrap();
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "create_file", "item": {"path": "copied.ufp", "root": "gcodes"}}]),
            WATCH,
        )
        .await;
    ws.call_until(
        "server.files.metadata",
        json!({"filename": "copied.ufp"}),
        json!({"filename": "copied.ufp", "slicer": "Cura"}),
        METADATA,
    )
    .await;
    // A file that isn't a UFP file isn't kept.
    assert_error(&orrery.upload("broken.ufp", b"G28\n", json!({})).await, 400, None);
    assert_eq!(orrery.download("gcodes/broken.ufp").await.status, 404);
}

/// The watcher leaves out what clients don't need. Where Moonraker announces every step,
/// Orrery waits until the folder is quiet and announces the outcome. See file-watcher in
/// docs/differences.md.
#[tokio::test]
async fn the_watcher_leaves_out_what_clients_dont_need() {
    let orrery = Orrery::new().start().await;
    let ws = orrery.ws().await;
    let data = orrery.data_path();
    let quiet = Duration::from_secs(1);

    // Written to a temporary file and renamed into place: one create_file, at the new name.
    std::fs::write(data.join("config/.printer.cfg.tmp"), "[printer]\n").unwrap();
    std::fs::rename(data.join("config/.printer.cfg.tmp"), data.join("config/printer.cfg")).unwrap();
    ws.expect_no_notification("notify_filelist_changed", json!([{"item": {"path": ".printer.cfg.tmp"}}]), quiet).await;
    ws.expect_notification(
        "notify_filelist_changed",
        json!([{"$exact": true, "action": "create_file", "item": {"path": "printer.cfg", "root": "config"}}]),
        WAIT,
    )
    .await;

    // A file made and removed again, such as a lock file, isn't announced.
    std::fs::write(data.join("gcodes/print.lock"), "1\n").unwrap();
    std::fs::remove_file(data.join("gcodes/print.lock")).unwrap();
    ws.expect_no_notification("notify_filelist_changed", json!(null), quiet).await;

    // .git folders aren't watched.
    std::fs::create_dir(data.join("config/.git")).unwrap();
    std::fs::write(data.join("config/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    ws.expect_no_notification("notify_filelist_changed", json!(null), quiet).await;

    // The thumbnails Orrery writes for a new file aren't announced.
    std::fs::write(data.join("gcodes/cube.gcode"), fixture("prusaslicer_cube.gcode")).unwrap();
    ws.expect_no_notification("notify_filelist_changed", json!([{"item": {"path": "$regex:thumbs"}}]), quiet).await;
    ws.expect_notification(
        "notify_filelist_changed",
        json!([{"action": "create_file", "item": {"path": "cube.gcode"}}]),
        WAIT,
    )
    .await;
}

#[tokio::test]
async fn processors_chain_in_priority_order() {
    let scripts = tempfile::tempdir().unwrap();
    let p_first = scripts.path().join("first");
    let p_second = scripts.path().join("second");
    orrery_testkit::write_executable(
        &p_first,
        "#!/bin/sh\ncp \"$1\" \"$2/out.gcode\"\necho '; proc-first' >> \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"estimated_time\": 100}}'\n",
        0o755,
    );
    orrery_testkit::write_executable(
        &p_second,
        "#!/bin/sh\ncp \"$1\" \"$2/out.gcode\"\necho '; proc-second' >> \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"estimated_time\": 200}}'\n",
        0o755,
    );
    let toml = format!(
        "[processor.second]\ncommand = {:?}\npriority = 20\npostprocess = \"upload\"\n\n[processor.first]\ncommand = {:?}\npriority = 10\npostprocess = \"upload\"\n",
        p_second.to_string_lossy(),
        p_first.to_string_lossy(),
    );
    let orrery = Orrery::new().orrery_toml(&toml).klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;

    let original = fixture("orca_cube.gcode.3mf");
    orrery.upload("cube.gcode.3mf", &original, json!({})).await.unwrap();

    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "cube.gcode.3mf"}}]),
            METADATA,
        )
        .await;
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "cube.gcode.3mf"})).await,
        json!({
            "estimated_time": 200,
            "file_processors": ["gcode_3mf", "gcode_metadata", "first", "second"],
        }),
    );

    let gcode = orrery.download("gcodes/cube.gcode.3mf").await;
    let text = String::from_utf8_lossy(&gcode.body);
    let first_idx = text.find("; proc-first").expect("first processor output missing");
    let second_idx = text.find("; proc-second").expect("second processor output missing");
    assert!(first_idx < second_idx, "processors ran out of order: {text}");
    assert_eq!(orrery.download("gcodes/cube.gcode.3mf?content=original").await.body, original);

    ws.call_ok("printer.print.start", json!({"filename": "cube.gcode.3mf"})).await;
    orrery
        .expect_klippy_request(
            json!({"method": "gcode/script", "params": {"script": "SDCARD_PRINT_FILE FILENAME=\".cache/cube.gcode.3mf.gcode\""}}),
            WAIT,
        )
        .await;
    orrery.klippy_update(json!({"print_stats": {"state": "printing", "filename": ".cache/cube.gcode.3mf.gcode"}}));
    ws.call_until(
        "printer.objects.query",
        json!({"objects": {"print_stats": ["filename"]}}),
        json!({"status": {"print_stats": {"filename": "cube.gcode.3mf"}}}),
        WAIT,
    )
    .await;
}

#[tokio::test]
async fn processed_gcode_routes_through_cache_and_cleans_up_on_delete() {
    let scripts = tempfile::tempdir().unwrap();
    let proc_script = scripts.path().join("est");
    orrery_testkit::write_executable(
        &proc_script,
        "#!/bin/sh\ncp \"$1\" \"$2/out.gcode\"\necho '; processed' >> \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"estimated_time\": 777}}'\n",
        0o755,
    );
    let toml = format!("[processor.est]\ncommand = {:?}\npostprocess = \"upload\"\n", proc_script.to_string_lossy());
    let orrery = Orrery::new().orrery_toml(&toml).klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;

    let orig = b"; estimated_time = 100\nG28\n";
    orrery.upload("cube.gcode", orig, json!({})).await.unwrap();
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "cube.gcode"}}]),
            METADATA,
        )
        .await;
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "cube.gcode"})).await,
        json!({
            "estimated_time": 777,
            "file_processors": ["gcode_metadata", "est"],
        }),
    );

    let dl = orrery.download("gcodes/cube.gcode").await;
    assert_eq!(dl.filename.as_deref(), Some("cube.gcode"));
    assert!(String::from_utf8_lossy(&dl.body).contains("; processed"));

    let orig_dl = orrery.download("gcodes/cube.gcode?content=original").await;
    assert_eq!(orig_dl.body, orig);

    ws.call_ok("printer.print.start", json!({"filename": "cube.gcode"})).await;
    orrery
        .expect_klippy_request(
            json!({"method": "gcode/script", "params": {"script": "SDCARD_PRINT_FILE FILENAME=\".cache/cube.gcode.gcode\""}}),
            WAIT,
        )
        .await;
    orrery.klippy_update(json!({"print_stats": {"state": "printing", "filename": ".cache/cube.gcode.gcode"}}));
    ws.call_until(
        "printer.objects.query",
        json!({"objects": {"print_stats": ["filename"]}}),
        json!({"status": {"print_stats": {"filename": "cube.gcode"}}}),
        WAIT,
    )
    .await;

    orrery.klippy_update(json!({"print_stats": {"state": "complete", "print_duration": 1.0, "total_duration": 1.0}}));
    // Wait until Orrery sees the print finish before deleting.
    ws.rpc()
        .expect_notification(
            "notify_history_changed",
            json!([{"action": "finished", "job": {"filename": "cube.gcode"}}]),
            WAIT,
        )
        .await;

    let cached_file = orrery.data_path().join("gcodes/.cache/cube.gcode.gcode");
    assert!(cached_file.is_file());
    ws.call_ok("server.files.delete_file", json!({"path": "gcodes/cube.gcode"})).await;
    assert!(!cached_file.exists());
}

#[tokio::test]
async fn postprocess_modes_print_always_manual_and_upload_with_print() {
    let scripts = tempfile::tempdir().unwrap();
    let p_print = scripts.path().join("on_print");
    let p_always = scripts.path().join("always");
    let p_manual = scripts.path().join("manual");
    let marker = scripts.path().join("manual_ran");
    orrery_testkit::write_executable(
        &p_print,
        "#!/bin/sh\ncp \"$1\" \"$2/out.gcode\"\necho '; on_print' >> \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"estimated_time\": 555}}'\n",
        0o755,
    );
    orrery_testkit::write_executable(
        &p_always,
        "#!/bin/sh\necho '{\"version\": 1, \"metadata\": {\"slicer\": \"AlwaysProc\"}}'\n",
        0o755,
    );
    orrery_testkit::write_executable(
        &p_manual,
        &format!("#!/bin/sh\ntouch {:?}\necho '{{\"version\": 1}}'\n", marker),
        0o755,
    );
    let toml = format!(
        "[processor.on_print]\ncommand = {:?}\npriority = 1\npostprocess = \"print\"\n\n[processor.always_p]\ncommand = {:?}\npriority = 2\npostprocess = \"always\"\n\n[processor.manual_only]\ncommand = {:?}\npriority = 3\npostprocess = \"manual\"\n",
        p_print.to_string_lossy(),
        p_always.to_string_lossy(),
        p_manual.to_string_lossy(),
    );
    let orrery = Orrery::new().orrery_toml(&toml).klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;

    // Upload without print=true: `always_p` runs in background, `on_print` and `manual_only` do not.
    orrery.upload("part.gcode", b"G28\n", json!({})).await.unwrap();
    ws.call_until(
        "server.files.metadata",
        json!({"filename": "part.gcode"}),
        json!({"file_processors": ["gcode_metadata", "always_p"], "slicer": "AlwaysProc"}),
        METADATA,
    )
    .await;
    assert!(!orrery.data_path().join("gcodes/.cache/part.gcode.gcode").exists());
    assert!(!marker.exists());

    // Starting the print runs `on_print` synchronously before Klippy receives SDCARD_PRINT_FILE.
    ws.call_ok("printer.print.start", json!({"filename": "part.gcode"})).await;
    orrery
        .expect_klippy_request(
            json!({"method": "gcode/script", "params": {"script": "SDCARD_PRINT_FILE FILENAME=\".cache/part.gcode.gcode\""}}),
            WAIT,
        )
        .await;
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "part.gcode"})).await,
        json!({
            "estimated_time": 555,
            "file_processors": ["gcode_metadata", "always_p", "on_print"],
        }),
    );
    assert!(!marker.exists());

    // Finish the first print before uploading another file with print=true.
    orrery.klippy_update(json!({"print_stats": {"state": "complete", "print_duration": 1.0, "total_duration": 1.0}}));
    ws.rpc()
        .expect_notification(
            "notify_history_changed",
            json!([{"action": "finished", "job": {"filename": "part.gcode"}}]),
            WAIT,
        )
        .await;

    // Upload with print=true runs both `on_print` and `always_p` synchronously before starting print.
    orrery.upload("auto.gcode", b"G28\n", json!({"print": "true"})).await.unwrap();
    orrery
        .expect_klippy_request(
            json!({"method": "gcode/script", "params": {"script": "SDCARD_PRINT_FILE FILENAME=\".cache/auto.gcode.gcode\""}}),
            WAIT,
        )
        .await;
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "auto.gcode"})).await,
        json!({
            "estimated_time": 555,
            "slicer": "AlwaysProc",
            "file_processors": ["gcode_metadata", "on_print", "always_p"],
        }),
    );
    assert!(!marker.exists());
}

#[tokio::test]
async fn background_processors_defer_while_printing_and_resume_after() {
    let scripts = tempfile::tempdir().unwrap();
    let p_bg = scripts.path().join("bg");
    orrery_testkit::write_executable(
        &p_bg,
        "#!/bin/sh\necho '{\"version\": 1, \"metadata\": {\"estimated_time\": 888}}'\n",
        0o755,
    );
    let toml = format!("[processor.bg]\ncommand = {:?}\npostprocess = \"upload\"\n", p_bg.to_string_lossy());
    let orrery = Orrery::new().orrery_toml(&toml).file("gcodes/other.gcode", "G28\n").klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;

    orrery.klippy_update(json!({"print_stats": {"state": "printing", "filename": "other.gcode"}}));
    ws.rpc()
        .expect_notification(
            "notify_history_changed",
            json!([{"action": "added", "job": {"filename": "other.gcode"}}]),
            WAIT,
        )
        .await;

    orrery.upload("deferred.gcode", b"G28\n", json!({})).await.unwrap();
    ws.rpc()
        .expect_no_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "deferred.gcode"}}]),
            Duration::from_millis(700),
        )
        .await;
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "deferred.gcode"})).await,
        json!({"file_processors": ["gcode_metadata"]}),
    );

    orrery.klippy_update(json!({"print_stats": {"state": "complete", "print_duration": 1.0, "total_duration": 1.0}}));
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "deferred.gcode"}}]),
            METADATA,
        )
        .await;
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "deferred.gcode"})).await,
        json!({"estimated_time": 888, "file_processors": ["gcode_metadata", "bg"]}),
    );
}

#[tokio::test]
async fn moving_processed_file_and_directory_preserves_cached_gcode() {
    let scripts = tempfile::tempdir().unwrap();
    let proc_script = scripts.path().join("est");
    orrery_testkit::write_executable(
        &proc_script,
        "#!/bin/sh\ncp \"$1\" \"$2/out.gcode\"\necho '; moved-proc' >> \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"estimated_time\": 321}}'\n",
        0o755,
    );
    let toml = format!("[processor.est]\ncommand = {:?}\npostprocess = \"upload\"\n", proc_script.to_string_lossy());
    let orrery = Orrery::new().orrery_toml(&toml).klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;

    orrery.upload("cube.gcode", b"G28\n", json!({"path": "dir_a"})).await.unwrap();
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "dir_a/cube.gcode"}}]),
            METADATA,
        )
        .await;

    // Move the file to a new path.
    ws.call_ok("server.files.move", json!({"source": "gcodes/dir_a/cube.gcode", "dest": "gcodes/dir_a/renamed.gcode"}))
        .await;
    assert!(!orrery.data_path().join("gcodes/.cache/dir_a/cube.gcode.gcode").exists());
    assert!(orrery.data_path().join("gcodes/.cache/dir_a/renamed.gcode.gcode").is_file());

    // Move the directory to a new directory name.
    ws.call_ok("server.files.move", json!({"source": "gcodes/dir_a", "dest": "gcodes/dir_b"})).await;
    assert!(!orrery.data_path().join("gcodes/.cache/dir_a").exists());
    assert!(orrery.data_path().join("gcodes/.cache/dir_b/renamed.gcode.gcode").is_file());

    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "dir_b/renamed.gcode"})).await,
        json!({"estimated_time": 321, "file_processors": ["gcode_metadata", "est"]}),
    );
    let dl = orrery.download("gcodes/dir_b/renamed.gcode").await;
    assert!(String::from_utf8_lossy(&dl.body).contains("; moved-proc"));
    assert_eq!(orrery.download("gcodes/dir_b/renamed.gcode?content=original").await.body, b"G28\n");

    ws.call_ok("printer.print.start", json!({"filename": "dir_b/renamed.gcode"})).await;
    orrery
        .expect_klippy_request(
            json!({"method": "gcode/script", "params": {"script": "SDCARD_PRINT_FILE FILENAME=\".cache/dir_b/renamed.gcode.gcode\""}}),
            WAIT,
        )
        .await;
}

#[tokio::test]
async fn estimator_wrapper_uses_klippy_config_and_skips_preprocessed_files() {
    let orrery = Orrery::new()
        .moonraker_conf("[analysis]\nplatform: linux\nenable_auto_analysis: True\n")
        .klippy("ready")
        .start()
        .await;

    // Wait for Klippy Ready to generate default_estimator_cfg.json.
    let cfg_path = orrery.data_path().join("tools/klipper_estimator/default_estimator_cfg.json");
    tokio::time::timeout(WAIT, async {
        while !cfg_path.is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("default_estimator_cfg.json should be generated on Klippy Ready");
    let cfg: serde_json::Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    assert!(cfg["max_velocity"].as_f64().is_some());
    assert!(cfg["max_acceleration"].as_f64().is_some());

    // Install a mock klipper_estimator_linux binary in tools/klipper_estimator/.
    let mock_est = orrery.data_path().join("tools/klipper_estimator/klipper_estimator_linux");
    let marker = orrery.data_path().join("estimator_ran.txt");
    orrery_testkit::write_executable(
        &mock_est,
        &format!(
            "#!/bin/sh\nset -e\n# args: --config_file <cfg> post-process <gcode>\ntest -f \"$2\"\necho \"$4\" >> {:?}\nsed -i 's/5m 0s/10m 5s/' \"$4\"\necho '; Processed by klipper_estimator v3.7.3' >> \"$4\"\n",
            marker.to_string_lossy()
        ),
        0o755,
    );

    let ws = orrery.client(Transport::Ws).await;
    let raw_gcode = b"; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\n; estimated printing time (normal mode) = 5m 0s\n";
    orrery.upload("cube.gcode", raw_gcode, json!({})).await.unwrap();
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "cube.gcode"}}]),
            METADATA,
        )
        .await;

    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "cube.gcode"})).await,
        json!({"estimated_time": 605, "file_processors": ["gcode_metadata", "klipper_estimator"]}),
    );
    let dl = orrery.download("gcodes/cube.gcode").await;
    assert!(String::from_utf8_lossy(&dl.body).contains("; Processed by klipper_estimator v3.7.3"));
    assert_eq!(orrery.download("gcodes/cube.gcode?content=original").await.body, raw_gcode);

    // Pre-processed file uploaded from slicer should be recognized immediately and not re-processed.
    let runs_before = std::fs::read_to_string(&marker).unwrap().lines().count();
    let pre_gcode = b"; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\n; estimated printing time (normal mode) = 2m 0s\n; Processed by klipper_estimator v3.7.3\n";
    orrery.upload("pre.gcode", pre_gcode, json!({})).await.unwrap();
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "pre.gcode"})).await,
        json!({"estimated_time": 120, "file_processors": ["gcode_metadata", "klipper_estimator"]}),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let runs_after = std::fs::read_to_string(&marker).unwrap().lines().count();
    assert_eq!(runs_before, runs_after);
}

#[tokio::test]
async fn disabling_builtin_ufp_processor_refuses_ufp_uploads() {
    let orrery = Orrery::new()
        .orrery_toml("[processor.ufp]\nenabled = false\n")
        .file("gcodes/existing.ufp", "not-gcode")
        .start()
        .await;
    assert_error_like(
        &orrery.upload("cube.ufp", &fixture("cura_cube.ufp"), json!({})).await,
        400,
        r"ufp processor is disabled in orrery\.toml",
    );
    let ws = orrery.ws().await;
    let info = ws.call_ok("server.info", None).await;
    assert_includes(
        &info,
        json!({
            "capabilities": {
                "file_formats": {
                    "formats": [
                        {"name": "gcode", "extensions": [".gcode", ".g", ".gco", ".nc"]},
                        {"name": "bgcode", "extensions": [".bgcode"]},
                        {"name": "gcode_3mf", "extensions": [".gcode.3mf"]},
                    ],
                },
            },
        }),
    );
    assert_eq!(ws.call_ok("server.files.list", Some(json!({"root": "gcodes"}))).await, json!([]));
    assert_includes(
        &ws.call_ok("server.files.get_directory", Some(json!({"path": "gcodes", "file_info": true}))).await,
        json!({"files": [{"filename": "existing.ufp", "file_info": {"printable": false}}]}),
    );
}

#[tokio::test]
async fn custom_extension_processor_chains_with_gcode_processor() {
    let scripts = tempfile::tempdir().unwrap();
    let p_gx = scripts.path().join("gx");
    let p_est = scripts.path().join("est");
    orrery_testkit::write_executable(
        &p_gx,
        "#!/bin/sh\nsed 's/^GX:/; converted from gx\\n/' \"$1\" > \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"slicer\": \"FlashPrint\"}}'\n",
        0o755,
    );
    orrery_testkit::write_executable(
        &p_est,
        "#!/bin/sh\ncp \"$1\" \"$2/out.gcode\"\necho '; estimated' >> \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"estimated_time\": 321}}'\n",
        0o755,
    );
    let toml = format!(
        "[processor.gx]\nextension = \".gx\"\ncommand = {:?}\npriority = -10\n\n[processor.est]\ncommand = {:?}\npriority = 0\npostprocess = \"upload\"\n",
        p_gx.to_string_lossy(),
        p_est.to_string_lossy(),
    );
    let orrery = Orrery::new().orrery_toml(&toml).klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;

    orrery.upload("part.gx", b"GX:G28\n", json!({})).await.unwrap();
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "part.gx"}}]),
            METADATA,
        )
        .await;

    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "part.gx"})).await,
        json!({
            "slicer": "FlashPrint",
            "estimated_time": 321,
            "file_processors": ["gx", "gcode_metadata", "est"],
        }),
    );

    let gcode = orrery.download("gcodes/part.gx").await;
    assert_eq!(gcode.filename.as_deref(), Some("part.gcode"));
    let body = String::from_utf8_lossy(&gcode.body);
    assert!(body.contains("; converted from gx"), "{body}");
    assert!(body.contains("; estimated"), "{body}");
}

#[tokio::test]
async fn negative_priority_gcode_processor_runs_synchronously_on_upload() {
    let scripts = tempfile::tempdir().unwrap();
    let p_sync = scripts.path().join("sync_proc");
    let p_async = scripts.path().join("async_proc");
    orrery_testkit::write_executable(
        &p_sync,
        "#!/bin/sh\ncp \"$1\" \"$2/out.gcode\"\necho '; sync-ran' >> \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"estimated_time\": 111}}'\n",
        0o755,
    );
    orrery_testkit::write_executable(
        &p_async,
        "#!/bin/sh\necho '{\"version\": 1, \"metadata\": {\"estimated_time\": 222}}'\n",
        0o755,
    );
    let toml = format!(
        "[processor.sync_proc]\ncommand = {:?}\npriority = -10\npostprocess = \"upload\"\n\n[processor.async_proc]\ncommand = {:?}\npriority = 0\npostprocess = \"upload\"\n",
        p_sync.to_string_lossy(),
        p_async.to_string_lossy(),
    );
    let orrery = Orrery::new().orrery_toml(&toml).file("gcodes/other.gcode", "G28\n").klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;

    // Even while printing, `priority < 0` runs synchronously on upload, while `priority >= 0` defers.
    orrery.klippy_update(json!({"print_stats": {"state": "printing", "filename": "other.gcode"}}));
    ws.rpc()
        .expect_notification(
            "notify_history_changed",
            json!([{"action": "added", "job": {"filename": "other.gcode"}}]),
            WAIT,
        )
        .await;

    orrery.upload("sync.gcode", b"G28\n", json!({})).await.unwrap();
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "sync.gcode"})).await,
        json!({
            "estimated_time": 111,
            "file_processors": ["gcode_metadata", "sync_proc"],
        }),
    );

    orrery.klippy_update(json!({"print_stats": {"state": "complete", "print_duration": 1.0, "total_duration": 1.0}}));
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "sync.gcode"}}]),
            METADATA,
        )
        .await;
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "sync.gcode"})).await,
        json!({
            "estimated_time": 222,
            "file_processors": ["gcode_metadata", "sync_proc", "async_proc"],
        }),
    );
}

#[tokio::test]
async fn gcode_metadata_processor_can_be_disabled_or_overridden() {
    let orrery_off = Orrery::new().orrery_toml("[processor.gcode_metadata]\nenabled = false\n").start().await;
    let ws_off = orrery_off.client(Transport::Ws).await;
    orrery_off
        .upload("cube.gcode", b"; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\n", json!({}))
        .await
        .unwrap();
    let md_off = ws_off.call_ok("server.files.metadata", json!({"filename": "cube.gcode"})).await;
    assert_eq!(md_off["file_processors"], json!([]));
    assert!(md_off.get("slicer").is_none());

    let orrery_async = Orrery::new().orrery_toml("[processor.gcode_metadata]\npriority = 10\n").start().await;
    let ws_async = orrery_async.client(Transport::Ws).await;
    orrery_async
        .upload("cube.gcode", b"; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\n", json!({}))
        .await
        .unwrap();
    ws_async
        .rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "cube.gcode"}}]),
            METADATA,
        )
        .await;
    assert_includes(
        &ws_async.call_ok("server.files.metadata", json!({"filename": "cube.gcode"})).await,
        json!({
            "slicer": "PrusaSlicer",
            "file_processors": ["gcode_metadata"],
        }),
    );
}

#[tokio::test]
async fn async_format_processor_runs_gcode_metadata_after_converting() {
    let scripts = tempfile::tempdir().unwrap();
    let p_gx = scripts.path().join("gx_proc");
    orrery_testkit::write_executable(
        &p_gx,
        "#!/bin/sh\nprintf '; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\\nG28\\n; estimated printing time (normal mode) = 2m 0s\\n' > \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\"}'\n",
        0o755,
    );
    let toml = format!("[processor.gx]\nextension = \".gx\"\ncommand = {:?}\npriority = 10\n", p_gx.to_string_lossy(),);
    let orrery = Orrery::new().orrery_toml(&toml).start().await;
    let ws = orrery.client(Transport::Ws).await;

    orrery.upload("part.gx", b"GXDATA", json!({})).await.unwrap();
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "part.gx"}}]),
            METADATA,
        )
        .await;
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "part.gx"})).await,
        json!({
            "slicer": "PrusaSlicer",
            "estimated_time": 120,
            "file_processors": ["gx", "gcode_metadata"],
        }),
    );
}

#[tokio::test]
async fn files_process_clean_slate_force_filter_and_bulk_queue() {
    let scripts = tempfile::tempdir().unwrap();
    let p_tag = scripts.path().join("tag_proc");
    let marker = scripts.path().join("runs.txt");
    orrery_testkit::write_executable(
        &p_tag,
        &format!(
            "#!/bin/sh\nset -e\necho \"$1\" >> {:?}\ncp \"$1\" \"$2/out.gcode\"\necho '; tagged' >> \"$2/out.gcode\"\necho '{{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {{\"estimated_time\": 777}}}}'\n",
            marker.to_string_lossy(),
        ),
        0o755,
    );
    let toml = format!("[processor.tag]\ncommand = {:?}\npostprocess = \"manual\"\n", p_tag.to_string_lossy(),);
    let orrery = Orrery::new().orrery_toml(&toml).start().await;
    let ws = orrery.client(Transport::Ws).await;

    let raw = b"; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\n";
    orrery.upload("cube.gcode", raw, json!({})).await.unwrap();
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "cube.gcode"})).await,
        json!({"file_processors": ["gcode_metadata"]}),
    );
    assert!(!marker.exists());

    // Unknown processor is rejected with 400.
    let err = ws.call("server.files.process", json!({"filename": "cube.gcode", "processors": ["nope"]})).await;
    assert_error_like(&err, 400, "Unknown or disabled processor");

    // Run only `tag` with force = false.
    let res = ws
        .call_ok("server.files.process", json!({"filename": "cube.gcode", "force": false, "processors": ["tag"]}))
        .await;
    assert_includes(&res, json!({"estimated_time": 777, "file_processors": ["gcode_metadata", "tag"]}));
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "cube.gcode"}}]),
            METADATA,
        )
        .await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);

    // force = false skips already-run processors.
    ws.call_ok("server.files.process", json!({"filename": "cube.gcode", "force": false, "processors": ["tag"]})).await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);

    // Default force = true does a clean-slate reprocess from the original file (no double-tagging).
    ws.call_ok("server.files.process", json!({"filename": "cube.gcode"})).await;
    ws.rpc()
        .expect_notification(
            "notify_filelist_changed",
            json!([{"action": "modify_file", "item": {"path": "cube.gcode"}}]),
            METADATA,
        )
        .await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);
    let dl = String::from_utf8(orrery.download("gcodes/cube.gcode").await.body).unwrap();
    assert_eq!(dl.matches("; tagged").count(), 1, "should not double-process: {dl}");
    assert_eq!(orrery.download("gcodes/cube.gcode?content=original").await.body, raw);

    // Bulk mode queues all matching printable files.
    orrery.upload("other.gcode", raw, json!({"path": "sub"})).await.unwrap();
    let bulk = ws.call_ok("server.files.process", json!({"all": true})).await;
    assert_eq!(bulk["queued"], json!(2));
    tokio::time::timeout(METADATA, async {
        loop {
            let st = ws.call_ok("server.files.process_status", json!({})).await;
            if st["queue"]["pending"] == json!(0) && st["queue"]["active"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("bulk queue should drain");
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "sub/other.gcode"})).await,
        json!({"estimated_time": 777, "file_processors": ["gcode_metadata", "tag"]}),
    );
}

#[tokio::test]
async fn files_process_status_reports_processors_and_queue_with_print_pause() {
    let scripts = tempfile::tempdir().unwrap();
    let p_slow = scripts.path().join("slow_proc");
    orrery_testkit::write_executable(&p_slow, "#!/bin/sh\nsleep 0.2\necho '{\"version\": 1}'\n", 0o755);
    let toml = format!("[processor.slow]\ncommand = {:?}\npostprocess = \"manual\"\n", p_slow.to_string_lossy(),);
    let orrery = Orrery::new().orrery_toml(&toml).klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;

    orrery.upload("a.gcode", b"G28\n", json!({})).await.unwrap();
    orrery.upload("b.gcode", b"G28\n", json!({})).await.unwrap();

    // Pause background processing while printing.
    orrery.klippy_update(json!({"print_stats": {"state": "printing", "filename": "a.gcode"}}));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let queued = ws.call_ok("server.files.process", json!({"all": true, "processors": ["slow"], "force": false})).await;
    assert_eq!(queued["queued"], json!(2));

    let status = orrery.http().get("/server/files/process/status").send().await.unwrap();
    assert_eq!(status["queue"]["paused_for_print"], json!(true));
    assert_eq!(status["queue"]["pending"], json!(2));
    let procs = status["processors"].as_array().unwrap();
    assert!(procs.iter().any(|p| p["name"] == "slow" && p["postprocess"] == "manual"));

    // Resume (standby) and wait for queue to finish.
    orrery.klippy_update(json!({"print_stats": {"state": "standby", "filename": ""}}));
    tokio::time::timeout(METADATA, async {
        loop {
            let st = ws.call_ok("server.files.process_status", json!({})).await;
            if st["queue"]["pending"] == json!(0) && st["queue"]["active"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("queue should drain after print ends");
}

#[tokio::test]
async fn analysis_compat_status_process_and_estimate() {
    // When [moonraker_compat] is disabled, server.analysis.* is not registered.
    let orrery_no_compat = Orrery::new()
        .orrery_toml("[moonraker_compat]\nenabled = false\n[presets]\nklipper_estimator = true\n")
        .start()
        .await;
    let err = orrery_no_compat.ws().await.call("server.analysis.status", Some(json!({}))).await.unwrap();
    assert_error_like(&err, -32601, "Method not found");

    // With [analysis] (moonraker_compat enabled), server.analysis.* is active.
    let orrery = Orrery::new()
        .moonraker_conf("[analysis]\nplatform: linux\nenable_auto_analysis: False\n")
        .klippy("ready")
        .start()
        .await;
    let cfg_path = orrery.data_path().join("tools/klipper_estimator/default_estimator_cfg.json");
    tokio::time::timeout(WAIT, async {
        while !cfg_path.is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("default_estimator_cfg.json should be generated");

    let mock_est = orrery.data_path().join("tools/klipper_estimator/klipper_estimator_linux");
    let marker = orrery.data_path().join("est_runs.txt");
    orrery_testkit::write_executable(
        &mock_est,
        &format!(
            "#!/bin/sh\nset -e\nif [ \"$1\" = \"--version\" ]; then\n  echo 'klipper_estimator v3.7.3'\n  exit 0\nfi\necho \"$4\" >> {:?}\nsed -i 's/5m 0s/10m 5s/' \"$4\"\necho '; Processed by klipper_estimator v3.7.3' >> \"$4\"\n",
            marker.to_string_lossy()
        ),
        0o755,
    );

    let ws = orrery.client(Transport::Ws).await;
    let status = ws.call_ok("server.analysis.status", json!({})).await;
    assert_includes(
        &status,
        json!({
            "estimator_executable": mock_est.to_string_lossy(),
            "estimator_ready": true,
            "estimator_version": "klipper_estimator v3.7.3",
            "estimator_config_exists": true,
            "using_default_config": true,
        }),
    );

    let raw = b"; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\n; estimated printing time (normal mode) = 5m 0s\n";
    orrery.upload("cube.gcode", raw, json!({})).await.unwrap();
    assert!(!marker.exists());

    // First estimate runs klipper_estimator once and caches the result.
    let est1 = ws.call_ok("server.analysis.estimate", json!({"filename": "cube.gcode"})).await;
    assert_includes(&est1, json!({"estimated_time": 605, "file_processors": ["gcode_metadata", "klipper_estimator"]}));
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);

    // Second estimate reuses cached output without running klipper_estimator again.
    let est2 = ws.call_ok("server.analysis.estimate", json!({"filename": "cube.gcode"})).await;
    assert_includes(&est2, json!({"estimated_time": 605}));
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);

    // server.analysis.process with force = true re-runs cleanly from original file.
    let proc_res = ws.call_ok("server.analysis.process", json!({"filename": "cube.gcode", "force": true})).await;
    assert_includes(
        &proc_res,
        json!({"estimated_time": 605, "file_processors": ["gcode_metadata", "klipper_estimator"]}),
    );
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);
    let dl = String::from_utf8(orrery.download("gcodes/cube.gcode").await.body).unwrap();
    assert_eq!(dl.matches("; Processed by klipper_estimator v3.7.3").count(), 1);

    // estimator_config override passes custom config to klipper_estimator.
    let custom_cfg = orrery.data_path().join("config/custom_est.json");
    std::fs::write(&custom_cfg, "{}").unwrap();
    let cfg_marker = orrery.data_path().join("cfg_used.txt");
    orrery_testkit::write_executable(
        &mock_est,
        &format!(
            "#!/bin/sh\nset -e\nif [ \"$1\" = \"--version\" ]; then\n  echo 'klipper_estimator v3.7.3'\n  exit 0\nfi\necho \"$2\" >> {:?}\necho \"$4\" >> {:?}\nsed -i 's/5m 0s/10m 5s/' \"$4\"\necho '; Processed by klipper_estimator v3.7.3' >> \"$4\"\n",
            cfg_marker.to_string_lossy(),
            marker.to_string_lossy()
        ),
        0o755,
    );
    ws.call_ok(
        "server.analysis.process",
        json!({"filename": "cube.gcode", "force": true, "estimator_config": "custom_est.json"}),
    )
    .await;
    let used_cfgs = std::fs::read_to_string(&cfg_marker).unwrap();
    assert!(used_cfgs.contains(&*custom_cfg.to_string_lossy()), "expected custom_est.json in {used_cfgs}");

    // Non-G-code format (.gcode.3mf) with force = false runs klipper_estimator on cached G-code.
    let plate = fixture("orca_cube.gcode.3mf");
    orrery.upload("plate.gcode.3mf", &plate, json!({})).await.unwrap();
    let est_3mf = ws.call_ok("server.analysis.estimate", json!({"filename": "plate.gcode.3mf"})).await;
    assert_includes(&est_3mf, json!({"file_processors": ["gcode_3mf", "gcode_metadata", "klipper_estimator"]}));
    let dl_3mf = String::from_utf8(orrery.download("gcodes/plate.gcode.3mf").await.body).unwrap();
    assert_eq!(dl_3mf.matches("; Processed by klipper_estimator v3.7.3").count(), 1);
}

#[tokio::test]
async fn files_process_async_and_path_scoped_bulk() {
    let scripts = tempfile::tempdir().unwrap();
    let p_tag = scripts.path().join("tag_proc");
    orrery_testkit::write_executable(
        &p_tag,
        "#!/bin/sh\nset -e\necho '{\"version\": 1, \"metadata\": {\"estimated_time\": 888}}'\n",
        0o755,
    );
    let toml = format!("[processor.tag]\ncommand = {:?}\npostprocess = \"manual\"\n", p_tag.to_string_lossy(),);
    let orrery = Orrery::new().orrery_toml(&toml).start().await;
    let ws = orrery.client(Transport::Ws).await;

    let raw = b"; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\n";
    orrery.upload("top.gcode", raw, json!({})).await.unwrap();
    orrery.upload("in_sub.gcode", raw, json!({"path": "sub"})).await.unwrap();

    // path-scoped bulk only queues files inside "sub".
    let bulk_sub = ws.call_ok("server.files.process", json!({"path": "sub"})).await;
    assert_eq!(bulk_sub["queued"], json!(1));
    tokio::time::timeout(METADATA, async {
        loop {
            let st = ws.call_ok("server.files.process_status", json!({})).await;
            if st["queue"]["pending"] == json!(0) && st["queue"]["active"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("sub queue should drain");
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "sub/in_sub.gcode"})).await,
        json!({"estimated_time": 888, "file_processors": ["gcode_metadata", "tag"]}),
    );
    assert_includes(
        &ws.call_ok("server.files.metadata", json!({"filename": "top.gcode"})).await,
        json!({"file_processors": ["gcode_metadata"]}),
    );

    // Single-file async = true enqueues and returns immediately, then completes in background.
    let queued = ws.call_ok("server.files.process", json!({"filename": "top.gcode", "async": true})).await;
    assert_eq!(queued, json!({"queued": 1, "filename": "top.gcode"}));
    ws.call_until(
        "server.files.metadata",
        json!({"filename": "top.gcode"}),
        json!({"estimated_time": 888, "file_processors": ["gcode_metadata", "tag"]}),
        METADATA,
    )
    .await;
}

#[tokio::test]
async fn process_and_analysis_enforce_viewer_vs_operator_roles() {
    let toml = "[moonraker_compat]\nenabled = true\n[presets]\nklipper_estimator = true\n[authorization.keys]\nviewer = [\"dashboard\"]\n";
    let orrery = Orrery::new().orrery_toml(toml).start().await;
    let http = orrery.http();
    let key = http.get("/orrery/access/key/get").query("name=dashboard").send().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_owned();

    // Viewer can read status endpoints.
    http.get("/server/files/process/status").header("X-Api-Key", &key).send().await.unwrap();
    http.get("/server/analysis/status").header("X-Api-Key", &key).send().await.unwrap();

    // Viewer cannot invoke operator mutating endpoints.
    assert_error_like(
        &http.post("/server/files/process").header("X-Api-Key", &key).json(json!({"all": true})).send().await,
        403,
        "operator",
    );
    assert_error_like(
        &http
            .post("/server/analysis/process")
            .header("X-Api-Key", &key)
            .json(json!({"filename": "cube.gcode"}))
            .send()
            .await,
        403,
        "operator",
    );
    assert_error_like(
        &http
            .post("/server/analysis/estimate")
            .header("X-Api-Key", &key)
            .json(json!({"filename": "cube.gcode"}))
            .send()
            .await,
        403,
        "operator",
    );
}

#[tokio::test]
async fn failing_processor_is_recorded_and_skipped_until_forced_reprocess() {
    let dir = tempfile::tempdir().unwrap();
    let proc_script = dir.path().join("flaky.sh");
    let runs_log = dir.path().join("runs.log");
    let fail_flag = dir.path().join("fail");
    std::fs::write(&fail_flag, "1").unwrap();
    orrery_testkit::write_executable(
        &proc_script,
        &format!(
            "#!/bin/sh\necho run >> {:?}\nif [ -f {:?} ]; then\n  printf '\\0\\0panic: broken gcode\\n' >&2\n  exit 1\nfi\necho '{{\"version\": 1, \"metadata\": {{\"estimated_time\": 456}}}}'\n",
            runs_log, fail_flag
        ),
        0o755,
    );
    let toml = format!("[processor.flaky]\ncommand = {:?}\npostprocess = \"always\"\n", proc_script.to_string_lossy());
    let orrery = Orrery::new().orrery_toml(&toml).klippy("ready").start().await;
    let ws = orrery.client(Transport::Ws).await;

    let raw = b"; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\n";
    orrery.upload("broken.gcode", raw, json!({})).await.unwrap();

    // Wait for the background processor run to execute and fail once.
    tokio::time::timeout(METADATA, async {
        loop {
            let runs = std::fs::read_to_string(&runs_log).unwrap_or_default();
            let st = ws.call_ok("server.files.process_status", json!({})).await;
            if runs.lines().count() >= 1 && st["queue"]["pending"] == json!(0) && st["queue"]["active"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("flaky processor should run once");
    assert_eq!(std::fs::read_to_string(&runs_log).unwrap().lines().count(), 1);

    // Internal _processor_failures must not be exposed to clients.
    let md = ws.call_ok("server.files.metadata", json!({"filename": "broken.gcode"})).await;
    assert_includes(&md, json!({"file_processors": ["gcode_metadata"], "_processor_failures": "$absent"}));

    // Restarting Orrery against the same data directory loads _processor_failures from SQLite
    // and startup scan_directory_metadata must not retry the failed processor.
    drop(ws);
    let orrery = orrery.restart().await;
    let ws = orrery.client(Transport::Ws).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(std::fs::read_to_string(&runs_log).unwrap().lines().count(), 1);

    // Moving the file re-checks upload processors via enqueue_upload_processors; failed processor must be skipped.
    ws.call_ok("server.files.move", json!({"source": "gcodes/broken.gcode", "dest": "gcodes/moved.gcode"})).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(std::fs::read_to_string(&runs_log).unwrap().lines().count(), 1);

    // Starting a print (postprocess = "always") must also skip the recorded failed processor.
    ws.call_ok("printer.print.start", json!({"filename": "moved.gcode"})).await;
    orrery
        .expect_klippy_request(
            json!({"method": "gcode/script", "params": {"script": "SDCARD_PRINT_FILE FILENAME=\"moved.gcode\""}}),
            WAIT,
        )
        .await;
    assert_eq!(std::fs::read_to_string(&runs_log).unwrap().lines().count(), 1);
    // Return Klippy to standby so background processor_worker resumes for subsequent checks.
    orrery.klippy_update(json!({"print_stats": {"state": "standby"}}));

    // Once fixed, server.files.process (force = true) clears _processor_failures and retries.
    std::fs::remove_file(&fail_flag).unwrap();
    let res = ws.call_ok("server.files.process", json!({"filename": "moved.gcode", "force": true})).await;
    assert_includes(&res, json!({"estimated_time": 456, "file_processors": ["gcode_metadata", "flaky"]}));
    assert_eq!(std::fs::read_to_string(&runs_log).unwrap().lines().count(), 2);

    // Explicit metascan also clears _processor_failures and re-queues upload processors.
    std::fs::write(&fail_flag, "1").unwrap();
    orrery.upload("broken2.gcode", raw, json!({})).await.unwrap();
    tokio::time::timeout(METADATA, async {
        loop {
            let runs = std::fs::read_to_string(&runs_log).unwrap_or_default();
            let st = ws.call_ok("server.files.process_status", json!({})).await;
            if runs.lines().count() >= 3 && st["queue"]["pending"] == json!(0) && st["queue"]["active"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("flaky processor should run on broken2.gcode");
    std::fs::remove_file(&fail_flag).unwrap();
    ws.call_ok("server.files.metascan", json!({"filename": "broken2.gcode"})).await;
    tokio::time::timeout(METADATA, async {
        loop {
            let runs = std::fs::read_to_string(&runs_log).unwrap_or_default();
            let st = ws.call_ok("server.files.process_status", json!({})).await;
            if runs.lines().count() >= 4 && st["queue"]["pending"] == json!(0) && st["queue"]["active"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("metascan should clear _processor_failures and retry");
    let md2 = ws.call_ok("server.files.metadata", json!({"filename": "broken2.gcode"})).await;
    assert_includes(&md2, json!({"estimated_time": 456, "file_processors": ["gcode_metadata", "flaky"]}));

    // Replacing/re-uploading a file also clears _processor_failures and re-runs upload processors.
    std::fs::write(&fail_flag, "1").unwrap();
    orrery.upload("broken3.gcode", raw, json!({})).await.unwrap();
    tokio::time::timeout(METADATA, async {
        loop {
            let runs = std::fs::read_to_string(&runs_log).unwrap_or_default();
            let st = ws.call_ok("server.files.process_status", json!({})).await;
            if runs.lines().count() >= 5 && st["queue"]["pending"] == json!(0) && st["queue"]["active"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("flaky processor should run on broken3.gcode");
    std::fs::remove_file(&fail_flag).unwrap();
    let fixed_raw = b"; generated by PrusaSlicer 2.7.1 on 2026-01-01 at 10:00:00\nG28\nG1 X0 Y0\n";
    orrery.upload("broken3.gcode", fixed_raw, json!({})).await.unwrap();
    tokio::time::timeout(METADATA, async {
        loop {
            let runs = std::fs::read_to_string(&runs_log).unwrap_or_default();
            let st = ws.call_ok("server.files.process_status", json!({})).await;
            if runs.lines().count() >= 6 && st["queue"]["pending"] == json!(0) && st["queue"]["active"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("re-uploading should clear _processor_failures and retry");
    let md3 = ws.call_ok("server.files.metadata", json!({"filename": "broken3.gcode"})).await;
    assert_includes(&md3, json!({"estimated_time": 456, "file_processors": ["gcode_metadata", "flaky"]}));
}
