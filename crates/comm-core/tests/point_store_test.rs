use comm_core::{PointError, PointStore, PointValue};

#[test]
fn register_and_read() {
    let store = PointStore::new(128);

    store.register("T", PointValue::Double(25.0)).unwrap();

    let state = store.get("T").unwrap();

    assert_eq!(state.value, PointValue::Double(25.0));
    assert_eq!(state.revision, 0);
}

#[test]
fn reject_duplicate_id() {
    let store = PointStore::new(128);

    store.register("T", PointValue::Double(25.0)).unwrap();

    assert!(matches!(
        store.register("T", PointValue::Double(30.0)),
        Err(PointError::AlreadyExists(_))
    ));
}

#[test]
fn reject_type_mismatch() {
    let store = PointStore::new(128);

    store.register("T", PointValue::Double(25.0)).unwrap();

    assert!(matches!(
        store.update("T", PointValue::Boolean(true)),
        Err(PointError::TypeMismatch(_))
    ));

    assert_eq!(store.get("T").unwrap().revision, 0);
}

#[tokio::test]
async fn publish_update_event() {
    let store = PointStore::new(128);

    store.register("T", PointValue::Double(25.0)).unwrap();

    let mut receiver = store.subscribe();

    store.update("T", PointValue::Double(26.0)).unwrap();

    let event = match receiver.recv().await.unwrap() {
        comm_core::RuntimeEvent::PointChanged(event) => event,
        comm_core::RuntimeEvent::Shutdown => {
            panic!("预期收到 PointChanged")
        }
    };

    assert_eq!(event.id, "T");
    assert_eq!(event.state.value, PointValue::Double(26.0));
    assert_eq!(event.state.revision, 1);
}
