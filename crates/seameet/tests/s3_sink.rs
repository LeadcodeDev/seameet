#![cfg(feature = "recording-s3")]

#[path = "common/sink_contract.rs"]
mod sink_contract;

use std::env;

use seameet::recording::{ObjectKey, RecordingSink, S3Sink, S3SinkConfig, SinkError};
use uuid::Uuid;

fn var(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| {
        panic!(
            "SEAMEET_TEST_S3_* not set: run `docker compose up -d rustfs && docker compose run --rm rustfs-init`"
        )
    })
}

fn config() -> S3SinkConfig {
    S3SinkConfig {
        bucket: var("SEAMEET_TEST_S3_BUCKET"),
        region: "us-east-1".to_owned(),
        endpoint: Some(var("SEAMEET_TEST_S3_ENDPOINT")),
        access_key_id: var("SEAMEET_TEST_S3_ACCESS_KEY_ID"),
        secret_access_key: var("SEAMEET_TEST_S3_SECRET_ACCESS_KEY"),
        allow_http: true,
        prefix: Some(format!("it-{}", Uuid::new_v4())),
    }
}

#[tokio::test]
async fn s3_sink_honours_the_contract() {
    let sink = S3Sink::new(config()).unwrap();
    sink_contract::contract(&sink, "c").await;
    sink.delete_prefix(&ObjectKey::new("c").unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn s3_missing_object_is_not_found() {
    let sink = S3Sink::new(config()).unwrap();
    let key = ObjectKey::new("nothing/here").unwrap();
    assert!(matches!(sink.get(&key).await, Err(SinkError::NotFound(_))));
}
