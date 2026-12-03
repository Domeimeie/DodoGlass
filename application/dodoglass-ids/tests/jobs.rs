use dodoglass_ids::{JobEvent, JobMessage, ManifestKeys, ObjectVersion, is_video_name};
use serde_json::json;

fn input() -> ObjectVersion {
    ObjectVersion {
        bucket: "ingest".into(),
        key: "sample.mp4".into(),
        etag: Some("e1".into()),
    }
}

fn message(event: JobEvent) -> JobMessage<ObjectVersion> {
    JobMessage {
        task: "sample-de8f39c7".into(),
        worker: "host-42".into(),
        input: input(),
        time_ms: 7,
        event,
    }
}

#[test]
fn accepted_is_a_flat_object_with_its_event_name() {
    assert_eq!(
        serde_json::to_value(message(JobEvent::Accepted)).unwrap(),
        json!({
            "event": "accepted",
            "task": "sample-de8f39c7",
            "worker": "host-42",
            "input": {"bucket": "ingest", "key": "sample.mp4", "etag": "e1"},
            "time_ms": 7,
        })
    );
}

#[test]
fn completed_and_failed_read_back_as_written() {
    for event in [
        JobEvent::Completed {
            manifests: ManifestKeys {
                hls: Some("sample-de8f39c7/hls/master.m3u8".into()),
                dash: None,
            },
        },
        JobEvent::Failed {
            error: "no progress".into(),
        },
    ] {
        let json = serde_json::to_vec(&message(event.clone())).unwrap();
        let back: JobMessage<ObjectVersion> = serde_json::from_slice(&json).unwrap();
        assert_eq!(back, message(event));
    }
}

#[test]
fn a_task_on_the_transcode_topic_is_bucket_key_and_etag() {
    let task: ObjectVersion =
        serde_json::from_str(r#"{"bucket":"ingest","key":"sample.mp4","etag":"e1"}"#).unwrap();
    assert_eq!(task, input());
}

#[test]
fn video_names() {
    assert!(is_video_name("a.mp4"));
    assert!(is_video_name("dir/A.MOV"));
    assert!(is_video_name("x.MkV"));
    assert!(!is_video_name("notes.txt"));
    assert!(!is_video_name("mp4"));
}
