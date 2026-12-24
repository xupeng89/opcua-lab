use comm_core::{
    PointError, PointStore, PointValue, StructureField, StructureFieldValue, StructureValue,
};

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

#[test]
fn write_external_distinguishes_missing_metadata_from_missing_point() {
    let store = PointStore::new(128);

    // 点位根本没注册 → NotFound。
    assert!(matches!(
        store.write_external("T", PointValue::Double(1.0)),
        Err(PointError::NotFound(_))
    ));

    // 注册了但没声明可写 → NotWritable（不是 NotFound：注册是成功的）。
    store.register("T", PointValue::Double(1.0)).unwrap();
    assert!(matches!(
        store.write_external("T", PointValue::Double(2.0)),
        Err(PointError::NotWritable(_))
    ));

    // 显式声明可写后写入成功，且事件里能看到新值。
    store
        .register_metadata(
            "T".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                write_limits: None,
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    let state = store.write_external("T", PointValue::Double(2.0)).unwrap();
    assert_eq!(state.value, PointValue::Double(2.0));
}

#[test]
fn unregister_removes_value_and_metadata_idempotently() {
    let store = PointStore::new(16);

    store.register("T", PointValue::Double(25.0)).unwrap();
    store
        .register_metadata(
            "T".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                write_limits: None,
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    store.unregister("T").unwrap();
    store.unregister("T").unwrap();

    assert!(matches!(store.get("T"), Err(PointError::NotFound(_))));
    store.register("T", PointValue::Double(3.5)).unwrap();
    assert_eq!(store.get("T").unwrap().value, PointValue::Double(3.5));
    assert!(matches!(
        store.write_external("T", PointValue::Double(4.0)),
        Err(PointError::NotWritable(_))
    ));
}

#[test]
fn write_external_enforces_limits_for_integer_scalars() {
    let store = PointStore::new(16);

    store.register("Level", PointValue::Int32(50)).unwrap();
    store
        .register_metadata(
            "Level".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                write_limits: Some(comm_core::WriteLimits::new(0.0, 100.0)),
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    assert_eq!(
        store
            .write_external("Level", PointValue::Int32(100))
            .unwrap()
            .value,
        PointValue::Int32(100)
    );
    assert!(matches!(
        store.write_external("Level", PointValue::Int32(101)),
        Err(PointError::OutOfRange { .. })
    ));
    assert!(matches!(
        store.write_external("Level", PointValue::Int32(-1)),
        Err(PointError::OutOfRange { .. })
    ));

    store.register("Big", PointValue::Int64(0)).unwrap();
    store
        .register_metadata(
            "Big".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                write_limits: Some(comm_core::WriteLimits::new(-1000.0, 1000.0)),
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    assert_eq!(
        store
            .write_external("Big", PointValue::Int64(-1000))
            .unwrap()
            .value,
        PointValue::Int64(-1000)
    );
    assert!(matches!(
        store.write_external("Big", PointValue::Int64(1001)),
        Err(PointError::OutOfRange { .. })
    ));
}

#[test]
fn structure_value_round_trips_and_skips_numeric_limits() {
    let value = comm_core::PointValue::Structure(comm_core::StructureValue {
        fields: vec![
            comm_core::StructureField {
                name: "Kp".into(),
                value: comm_core::StructureFieldValue::Double(1.5),
            },
            comm_core::StructureField {
                name: "Enabled".into(),
                value: comm_core::StructureFieldValue::Boolean(true),
            },
            comm_core::StructureField {
                name: "Name".into(),
                value: comm_core::StructureFieldValue::String("pid".into()),
            },
            comm_core::StructureField {
                name: "Curve".into(),
                value: comm_core::StructureFieldValue::DoubleArray(vec![1.0, 2.5]),
            },
            comm_core::StructureField {
                name: "Codes".into(),
                value: comm_core::StructureFieldValue::Int32Array(vec![3, -4]),
            },
            comm_core::StructureField {
                name: "Inner".into(),
                value: comm_core::StructureFieldValue::Structure(Box::new(
                    comm_core::StructureValue {
                        fields: vec![comm_core::StructureField {
                            name: "X".into(),
                            value: comm_core::StructureFieldValue::Double(2.5),
                        }],
                    },
                )),
            },
        ],
    });
    let json = serde_json::to_string(&value).expect("序列化结构值失败");
    let decoded: comm_core::PointValue = serde_json::from_str(&json).expect("反序列化结构值失败");
    assert_eq!(decoded, value);

    let store = PointStore::new(8);
    store.register("Pid", value.clone()).unwrap();
    store
        .register_metadata(
            "Pid".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                write_limits: Some(comm_core::WriteLimits::new(0.0, 1.0)),
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    // 结构值不走数值 limits 比较（limits 仅约束 Double/Int32/Int64 标量）。
    assert_eq!(
        store.write_external("Pid", value.clone()).unwrap().value,
        value
    );
}

#[test]
fn replace_value_preserves_state_and_does_not_broadcast() {
    let store = PointStore::new(16);
    store.register("T", PointValue::Int32(25)).unwrap();
    let before = store.get("T").unwrap();
    let mut receiver = store.subscribe();

    let after = store.replace_value("T", PointValue::Double(25.0)).unwrap();

    assert_eq!(after.value, PointValue::Double(25.0));
    assert_eq!(after.quality, before.quality);
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.timestamp, before.timestamp);
    assert!(matches!(
        receiver.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
}

#[test]
fn reject_embedded_nul_strings() {
    let store = PointStore::new(16);
    let error = store
        .register("Label", PointValue::String("bad\0text".into()))
        .expect_err("注册含 NUL 的 String 点位应失败");
    assert!(matches!(error, PointError::InvalidValue(_)), "{error}");

    store
        .register("Label", PointValue::String("ok".into()))
        .unwrap();
    store
        .register_metadata(
            "Label".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                write_limits: None,
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    let error = store
        .write_external("Label", PointValue::String("bad\0text".into()))
        .expect_err("写入含 NUL 的 String 应失败");
    assert!(matches!(error, PointError::InvalidValue(_)), "{error}");
    let state = store.get("Label").unwrap();
    assert_eq!(state.value, PointValue::String("ok".into()));
    assert_eq!(state.revision, 0);

    let structure = PointValue::Structure(StructureValue {
        fields: vec![StructureField {
            name: "Name".into(),
            value: StructureFieldValue::String("bad\0text".into()),
        }],
    });
    assert!(matches!(
        store.register("Struct", structure),
        Err(PointError::InvalidValue(_))
    ));

    for number in [f64::NAN, f64::INFINITY] {
        let structure = PointValue::Structure(StructureValue {
            fields: vec![StructureField {
                name: "Value".into(),
                value: StructureFieldValue::Double(number),
            }],
        });
        assert!(matches!(
            store.register("Struct", structure),
            Err(PointError::InvalidValue(_))
        ));
        let array_structure = PointValue::Structure(StructureValue {
            fields: vec![StructureField {
                name: "Values".into(),
                value: StructureFieldValue::DoubleArray(vec![1.0, number]),
            }],
        });
        assert!(matches!(
            store.register("ArrayStruct", array_structure),
            Err(PointError::InvalidValue(_))
        ));
    }

    let nested = PointValue::Structure(StructureValue {
        fields: vec![StructureField {
            name: "Inner".into(),
            value: StructureFieldValue::Structure(Box::new(StructureValue {
                fields: vec![StructureField {
                    name: "X".into(),
                    value: StructureFieldValue::Double(f64::NAN),
                }],
            })),
        }],
    });
    let error = store
        .register("Struct", nested)
        .expect_err("嵌套 Double NaN 应被拒绝");
    assert!(
        matches!(error, PointError::InvalidValue(ref message) if message.contains("Inner.X")),
        "{error}"
    );
}

#[test]
fn write_limits_are_independent_of_engineering_range_and_skip_non_numeric_types() {
    let store = PointStore::new(128);
    store
        .register("Temperature", PointValue::Double(25.0))
        .unwrap();
    store
        .register_metadata(
            "Temperature".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                engineering_unit: Some(comm_core::EngineeringUnit::new("°C", 4408652)),
                engineering_range: Some(comm_core::EngineeringRange::new(0.0, 200.0)),
                write_limits: Some(comm_core::WriteLimits::new(0.0, 150.0)),
            },
        )
        .unwrap();

    // 写入限制含边界；超过写入限制被拒，即使仍处于工程量程 0..200 内。
    store
        .write_external("Temperature", PointValue::Double(150.0))
        .expect("边界值允许写入");
    assert!(matches!(
        store.write_external("Temperature", PointValue::Double(150.1)),
        Err(PointError::OutOfRange { .. })
    ));
    assert!(matches!(
        store.write_external("Temperature", PointValue::Double(180.0)),
        Err(PointError::OutOfRange { .. })
    ));
    assert!(matches!(
        store.write_external("Temperature", PointValue::Double(-0.1)),
        Err(PointError::OutOfRange { .. })
    ));

    // 只有工程量程、没有写入限制时不做写入校验。
    store.register("Pressure", PointValue::Double(1.0)).unwrap();
    store
        .register_metadata(
            "Pressure".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                engineering_range: Some(comm_core::EngineeringRange::new(0.0, 10.0)),
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    store
        .write_external("Pressure", PointValue::Double(500.0))
        .expect("工程量程不参与写入校验");

    // 非数值类型不做数值范围校验（即使元数据里带 write_limits）。
    store
        .register("Label", PointValue::String("old".into()))
        .unwrap();
    store
        .register_metadata(
            "Label".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                write_limits: Some(comm_core::WriteLimits::new(0.0, 1.0)),
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    store
        .write_external("Label", PointValue::String("new".into()))
        .expect("String 不受数值写入限制约束");

    store
        .register("Running", PointValue::Boolean(false))
        .unwrap();
    store
        .register_metadata(
            "Running".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                write_limits: Some(comm_core::WriteLimits::new(0.0, 1.0)),
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    store
        .write_external("Running", PointValue::Boolean(true))
        .expect("Boolean 不受数值写入限制约束");

    // 只读点位即使带 write_limits 也不能写。
    store.register("Locked", PointValue::Double(0.0)).unwrap();
    store
        .register_metadata(
            "Locked".into(),
            comm_core::PointMetadata {
                access: comm_core::AccessLevel::READ_ONLY,
                write_limits: Some(comm_core::WriteLimits::new(0.0, 10.0)),
                ..comm_core::PointMetadata::default()
            },
        )
        .unwrap();
    assert!(matches!(
        store.write_external("Locked", PointValue::Double(1.0)),
        Err(PointError::NotWritable(_))
    ));
}
