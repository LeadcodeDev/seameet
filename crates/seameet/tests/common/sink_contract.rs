use bytes::Bytes;
use seameet::recording::{ObjectKey, RecordingSink, SinkError, SinkWriter};

fn key(prefix: &str, rest: &str) -> ObjectKey {
    ObjectKey::new(&format!("{prefix}/{rest}")).unwrap()
}

pub async fn contract<S: RecordingSink>(sink: &S, prefix: &str) {
    let k = key(prefix, "one");
    sink.put(&k, Bytes::from_static(b"first")).await.unwrap();
    assert_eq!(sink.get(&k).await.unwrap(), Bytes::from_static(b"first"));
    sink.put(&k, Bytes::from_static(b"second")).await.unwrap();
    assert_eq!(sink.get(&k).await.unwrap(), Bytes::from_static(b"second"));

    let missing = key(prefix, "missing");
    assert!(matches!(
        sink.get(&missing).await,
        Err(SinkError::NotFound(_))
    ));

    const MIB: usize = 1024 * 1024;
    let big = key(prefix, "big");
    let chunks = [
        Bytes::from(vec![1u8; 2 * MIB]),
        Bytes::from(vec![2u8; 4 * MIB]),
        Bytes::from(vec![3u8; 1]),
    ];
    let mut writer = sink.create(&big).await.unwrap();
    for chunk in &chunks {
        writer.write(chunk.clone()).await.unwrap();
    }
    writer.finish().await.unwrap();
    let expected: Vec<u8> = chunks.iter().flat_map(|c| c.iter().copied()).collect();
    assert_eq!(expected.len(), 6 * MIB + 1);
    assert_eq!(sink.get(&big).await.unwrap().as_ref(), expected.as_slice());

    let aborted = key(prefix, "aborted");
    let mut writer = sink.create(&aborted).await.unwrap();
    writer.write(Bytes::from_static(b"partial")).await.unwrap();
    writer.abort().await.unwrap();
    assert!(matches!(
        sink.get(&aborted).await,
        Err(SinkError::NotFound(_))
    ));

    let big_aborted = key(prefix, "big-aborted");
    let mut writer = sink.create(&big_aborted).await.unwrap();
    writer.write(Bytes::from(vec![9u8; 6 * MIB])).await.unwrap();
    writer.abort().await.unwrap();
    assert!(matches!(
        sink.get(&big_aborted).await,
        Err(SinkError::NotFound(_))
    ));

    for name in ["p/a", "p/b/c", "q/x"] {
        sink.put(&key(prefix, name), Bytes::from_static(b"x"))
            .await
            .unwrap();
    }
    let mut listed = sink.list(&key(prefix, "p")).await.unwrap();
    listed.sort();
    assert_eq!(listed, [key(prefix, "p/a"), key(prefix, "p/b/c")]);
    assert!(sink.list(&key(prefix, "none")).await.unwrap().is_empty());
    sink.put(&key(prefix, "p/d"), Bytes::from_static(b"x"))
        .await
        .unwrap();
    sink.delete(&key(prefix, "p/d")).await.unwrap();
    sink.delete(&key(prefix, "p/d")).await.unwrap();
    assert!(matches!(
        sink.get(&key(prefix, "p/d")).await,
        Err(SinkError::NotFound(_))
    ));
    assert!(sink.get(&key(prefix, "p/a")).await.is_ok());

    sink.delete_prefix(&key(prefix, "p")).await.unwrap();
    assert!(matches!(
        sink.get(&key(prefix, "p/a")).await,
        Err(SinkError::NotFound(_))
    ));
    assert!(matches!(
        sink.get(&key(prefix, "p/b/c")).await,
        Err(SinkError::NotFound(_))
    ));
    assert!(sink.get(&key(prefix, "q/x")).await.is_ok());
    sink.delete_prefix(&key(prefix, "p")).await.unwrap();
}
