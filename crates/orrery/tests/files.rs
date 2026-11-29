//! Files Orrery reads that Moonraker doesn't (UFP, binary G-code, sliced 3MF), what
//! `file_info` tells clients about each file, and what the file watcher announces.
//! See docs/design/2026-11-27-file-tools.md and docs/design/2026-11-27-file-info.md.

use std::time::Duration;

use orrery_testkit::{Orrery, Transport, assert_error, assert_includes, fixture};
use serde_json::{Value, json};

/// How long a notification or a request to Klippy may take, as in the conformance cases.
const WAIT: Duration = Duration::from_secs(3);
/// How long reading a file's metadata in the background may take.
const METADATA: Duration = Duration::from_secs(5);
/// How long the watcher may take to announce a file written to disk.
const WATCH: Duration = Duration::from_secs(10);

/// Panics unless `outcome` is a 400 whose message matches the regular expression `pattern`.
#[track_caller]
fn assert_refused(outcome: &orrery_testkit::client::Outcome, pattern: &str) {
    assert_error(outcome, 400, None);
    let message = &outcome.as_ref().unwrap_err().message;
    assert_includes(&json!(message), json!(format!("$regex:{pattern}")));
}

fn object(value: Value) -> serde_json::Map<String, Value> {
    let Value::Object(map) = value else { panic!("{value} isn't an object") };
    map
}

/// PrusaSlicer's binary G-code is kept as it was, and printed as text G-code. Moonraker can't
/// print a .bgcode file. Orrery keeps cube.bgcode, and its reader writes the G-code text
/// PrusaSlicer's own conversion writes, which Klipper prints and the G-code reader reads the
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
    assert_refused(
        &orrery.upload("cube.bgcode", b"G28\n", json!({})).await,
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
    // A .ufp is in Moonraker's G-code extensions, but its format is the reader's.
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
    orrery.klippy().update_objects(&object(json!({"print_stats": {"state": "printing", "filename": "a.gcode"}})));
    ws.rpc()
        .expect_notification(
            "notify_history_changed",
            json!([{"action": "added", "job": {"filename": "a.gcode"}, "file_info": {"a.gcode": {"printable": true}}}]),
            WAIT,
        )
        .await;
    orrery.klippy().update_objects(&object(
        json!({"print_stats": {"state": "complete", "print_duration": 1.0, "total_duration": 1.0}}),
    ));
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
    assert_refused(
        &orrery.upload("cube.gcode.3mf", b"G28\n", json!({})).await,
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
    orrery
        .klippy()
        .update_objects(&object(json!({"print_stats": {"state": "printing", "filename": ".cache/cube.ufp.gcode"}})));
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
