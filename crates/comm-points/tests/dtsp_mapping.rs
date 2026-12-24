use comm_points::{
    AccessLevel, DtspFieldSpec, DtspFieldValueSpec, DtspMapping, DtspValueSpec, PointDataType,
    PointsConfig, WriteLimits, validate_points,
};
use std::collections::BTreeSet;

fn parse(toml: &str) -> PointsConfig {
    toml::from_str(toml).expect("测试 TOML 解析失败")
}

const BASE_CONFIG: &str = r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "Mode"
display_name = "模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[struct_types]]
id = "Inner"
display_name = "Inner"
fields = [
  { name = "flag", data_type = "boolean" },
  { name = "samples", data_type = "double_array" },
]

[[struct_types]]
id = "Outer"
display_name = "Outer"
fields = [
  { name = "inner", data_type = "structure", struct_type = "Inner" },
  { name = "inner_list", data_type = "structure", struct_type = "Inner", value_rank = 1 },
  { name = "mode", data_type = "enum", enum_type = "Mode" },
  { name = "note", data_type = "string", optional = true },
]
"#;

fn full_config() -> PointsConfig {
    let content = format!(
        r#"{BASE_CONFIG}
[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"
[points.dtsp]
id = "line.temperature"

[[points]]
id = "ValveOpening"
parent = "Process"
browse_name = "ValveOpening"
display_name = "阀门开度"
point_kind = "setpoint"
data_type = "double"
initial_value = 50.0
access = "read_write"
write_limits = {{ min = 0.0, max = 100.0 }}
[points.dtsp]
id = "line.valve_opening"

[[points]]
id = "OperatingMode"
parent = "Process"
browse_name = "OperatingMode"
display_name = "运行模式"
point_kind = "telemetry"
data_type = "enum"
enum_type = "Mode"
initial_value = "Run"
access = "read_only"
[points.dtsp]
id = "line.mode"

[[points]]
id = "Trend"
parent = "Process"
browse_name = "Trend"
display_name = "趋势"
point_kind = "telemetry"
data_type = "double_array"
initial_value = [1.0, 2.0, 3.0, 4.0]
access = "read_only"
[points.dtsp]
id = "line.trend"

[[points]]
id = "Counts"
parent = "Process"
browse_name = "Counts"
display_name = "计数"
point_kind = "telemetry"
data_type = "int32_array"
initial_value = [1, 2, 3]
access = "read_only"
[points.dtsp]
id = "line.counts"

[[points]]
id = "Device"
parent = "Process"
browse_name = "Device"
display_name = "设备"
point_kind = "telemetry"
data_type = "structure"
struct_type = "Outer"
access = "read_only"
[points.initial_value]
inner = {{ flag = true, samples = [1.0, 2.0] }}
inner_list = [{{ flag = false, samples = [3.0, 4.0] }}, {{ flag = true, samples = [] }}]
mode = "Run"
[points.dtsp]
id = "line.device"
"#
    );
    parse(&content)
}

#[test]
fn maps_scalars_enums_arrays_and_structure_with_nested_optional_fields() {
    let config = full_config();
    validate_points(&config).expect("测试配置应通过配置层校验");

    let mapping = DtspMapping::from_points(&config).expect("合法 DTSP 配置应构建映射");
    assert_eq!(mapping.len(), 6);
    assert!(!mapping.is_empty());

    let temperature = mapping
        .get_by_dtsp_id("line.temperature")
        .expect("应能按 dtsp_id 查找");
    assert_eq!(temperature.point_id, "Temperature");
    assert_eq!(temperature.access, AccessLevel::READ_ONLY);
    assert!(!temperature.writable);
    assert!(!temperature.is_writable());
    assert_eq!(temperature.write_limits, None);
    assert_eq!(temperature.value, DtspValueSpec::Double);
    assert_eq!(
        mapping
            .get_by_point_id("Temperature")
            .map(|spec| spec.dtsp_id.clone()),
        Some("line.temperature".to_owned())
    );

    let valve = mapping
        .get_by_dtsp_id("line.valve_opening")
        .expect("应能按 dtsp_id 查找设定值");
    assert_eq!(valve.access, AccessLevel::READ_WRITE);
    assert!(valve.writable);
    assert_eq!(valve.write_limits, Some(WriteLimits::new(0.0, 100.0)));

    let mode = mapping.get_by_dtsp_id("line.mode").expect("枚举点位应映射");
    assert_eq!(
        mode.value,
        DtspValueSpec::Enum(comm_points::DtspEnumSpec {
            enum_type: "Mode".to_owned(),
            values: BTreeSet::from([0, 1]),
        })
    );

    let trend = mapping
        .get_by_dtsp_id("line.trend")
        .expect("数组点位应映射");
    assert_eq!(trend.value, DtspValueSpec::DoubleArray { len: 4 });
    let counts = mapping
        .get_by_dtsp_id("line.counts")
        .expect("数组点位应映射");
    assert_eq!(counts.value, DtspValueSpec::Int32Array { len: 3 });

    let device = mapping
        .get_by_dtsp_id("line.device")
        .expect("结构点位应映射");
    let DtspValueSpec::Structure(outer) = &device.value else {
        panic!("Device 应映射为 Structure");
    };
    assert_eq!(outer.struct_type, "Outer");
    assert_eq!(outer.fields.len(), 4);
    assert_eq!(
        outer.fields,
        vec![
            DtspFieldSpec {
                name: "inner".to_owned(),
                optional: false,
                value: DtspFieldValueSpec::Structure(Box::new(comm_points::DtspStructureSpec {
                    struct_type: "Inner".to_owned(),
                    fields: vec![
                        DtspFieldSpec {
                            name: "flag".to_owned(),
                            optional: false,
                            value: DtspFieldValueSpec::Boolean,
                        },
                        DtspFieldSpec {
                            name: "samples".to_owned(),
                            optional: false,
                            value: DtspFieldValueSpec::DoubleArray,
                        },
                    ],
                })),
            },
            DtspFieldSpec {
                name: "inner_list".to_owned(),
                optional: false,
                value: DtspFieldValueSpec::StructureArray(Box::new(
                    comm_points::DtspStructureSpec {
                        struct_type: "Inner".to_owned(),
                        fields: vec![
                            DtspFieldSpec {
                                name: "flag".to_owned(),
                                optional: false,
                                value: DtspFieldValueSpec::Boolean,
                            },
                            DtspFieldSpec {
                                name: "samples".to_owned(),
                                optional: false,
                                value: DtspFieldValueSpec::DoubleArray,
                            },
                        ],
                    }
                )),
            },
            DtspFieldSpec {
                name: "mode".to_owned(),
                optional: false,
                value: DtspFieldValueSpec::Enum(comm_points::DtspEnumSpec {
                    enum_type: "Mode".to_owned(),
                    values: BTreeSet::from([0, 1]),
                }),
            },
            DtspFieldSpec {
                name: "note".to_owned(),
                optional: true,
                value: DtspFieldValueSpec::String,
            },
        ]
    );

    let point_ids: Vec<&str> = mapping.iter().map(|spec| spec.point_id.as_str()).collect();
    assert_eq!(
        point_ids,
        vec![
            "Temperature",
            "ValveOpening",
            "OperatingMode",
            "Trend",
            "Counts",
            "Device"
        ],
        "映射顺序应保持配置顺序"
    );
}

#[test]
fn empty_config_builds_empty_mapping() {
    let mapping = DtspMapping::from_points(&parse("")).expect("没有点位应构建空映射");
    assert!(mapping.is_empty());
    assert_eq!(mapping.len(), 0);
    assert!(mapping.iter().next().is_none());
    assert!(mapping.get_by_dtsp_id("missing").is_none());
    assert!(mapping.get_by_point_id("missing").is_none());
}

#[test]
fn struct_sugar_expands_and_copies_field_level_dtsp_mappings() {
    let content = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Reactor"
parent = "Process"
browse_name = "Reactor"
display_name = "反应器"
point_kind = "telemetry"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Temperature"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 10.0
access = "read_only"
[points.struct.fields.dtsp]
id = "reactor.temperature"

[[points.struct.fields]]
id = "Valve"
browse_name = "Valve"
display_name = "阀门"
point_kind = "setpoint"
data_type = "double"
initial_value = 50.0
access = "read_write"
write_limits = { min = 0.0, max = 100.0 }
[points.struct.fields.dtsp]
id = "reactor.valve"
"#;
    let expanded = parse(content)
        .expand_structs()
        .expect("struct 语法糖应成功展开");
    validate_points(&expanded).expect("展开后的配置应通过校验");

    let mapping = DtspMapping::from_points(&expanded).expect("展开后字段级 dtsp 应可映射");
    assert_eq!(mapping.len(), 2);

    let temperature = mapping
        .get_by_dtsp_id("reactor.temperature")
        .expect("字段 dtsp 应复制到展开后的子点位");
    assert_eq!(temperature.point_id, "Reactor.Temperature");
    assert!(!temperature.writable);
    assert_eq!(temperature.value, DtspValueSpec::Double);

    let valve = mapping
        .get_by_dtsp_id("reactor.valve")
        .expect("字段 dtsp 应复制到展开后的子点位");
    assert_eq!(valve.point_id, "Reactor.Valve");
    assert!(valve.writable);
    assert_eq!(valve.write_limits, Some(WriteLimits::new(0.0, 100.0)));
}

#[test]
fn rejects_duplicate_dtsp_id() {
    let content = format!(
        r#"{BASE_CONFIG}
[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"
[points.dtsp]
id = "dup"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "压力"
point_kind = "telemetry"
data_type = "double"
initial_value = 1.0
access = "read_only"
[points.dtsp]
id = "dup"
"#
    );
    let error =
        DtspMapping::from_points(&parse(&content)).expect_err("重复 dtsp_id 应拒绝构建映射");
    assert_eq!(error.point_id.as_deref(), Some("Pressure"));
    assert!(
        error.to_string().contains("DTSP 点位 ID 重复: dup"),
        "{error}"
    );
}

#[test]
fn rejects_telemetry_or_status_read_write_mapping() {
    for (point_kind, point_id) in [("telemetry", "TelemetryPoint"), ("status", "StatusPoint")] {
        let content = format!(
            r#"{BASE_CONFIG}
[[points]]
id = "{point_id}"
parent = "Process"
browse_name = "{point_id}"
display_name = "{point_id}"
point_kind = "{point_kind}"
data_type = "double"
initial_value = 1.0
access = "read_write"
[points.dtsp]
id = "line.{point_id}"
"#
        );
        let error = DtspMapping::from_points(&parse(&content))
            .expect_err("telemetry/status 可写映射应被拒绝");
        assert_eq!(error.point_id.as_deref(), Some(point_id));
        assert!(
            error
                .to_string()
                .contains("telemetry/status 点位必须为 read_only"),
            "{error}"
        );
    }
}

#[test]
fn rejects_empty_or_nul_dtsp_id() {
    for (bad_id, expected) in [
        ("id = \"   \"", "dtsp.id 不能为空"),
        ("id = \"line\\u0000x\"", "dtsp.id 不能包含 NUL"),
    ] {
        let content = format!(
            r#"{BASE_CONFIG}
[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"
[points.dtsp]
{bad_id}
"#
        );
        let error = DtspMapping::from_points(&parse(&content)).expect_err("非法 dtsp.id 应拒绝");
        assert_eq!(error.point_id.as_deref(), Some("Temperature"));
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn rejects_unexpanded_struct_and_invalid_type_references() {
    let unexpanded = format!(
        r#"{BASE_CONFIG}
[[points]]
id = "Reactor"
parent = "Process"
browse_name = "Reactor"
display_name = "反应器"
data_type = "struct"
access = "read_only"
[points.dtsp]
id = "reactor"
"#
    );
    let error = DtspMapping::from_points(&parse(&unexpanded)).expect_err("未展开 struct 应报错");
    assert!(error.to_string().contains("struct"), "{error}");

    let missing_enum = format!(
        r#"{BASE_CONFIG}
[[points]]
id = "OperatingMode"
parent = "Process"
browse_name = "OperatingMode"
display_name = "运行模式"
data_type = "enum"
enum_type = "MissingMode"
initial_value = "Idle"
access = "read_only"
[points.dtsp]
id = "line.mode"
"#
    );
    let error = DtspMapping::from_points(&parse(&missing_enum)).expect_err("未知枚举应报错");
    assert!(
        error.to_string().contains("找不到枚举类型 MissingMode"),
        "{error}"
    );

    let missing_struct = format!(
        r#"{BASE_CONFIG}
[[points]]
id = "Device"
parent = "Process"
browse_name = "Device"
display_name = "设备"
data_type = "structure"
struct_type = "MissingStruct"
initial_value = {{}}
access = "read_only"
[points.dtsp]
id = "line.device"
"#
    );
    let error = DtspMapping::from_points(&parse(&missing_struct)).expect_err("未知结构应报错");
    assert!(
        error.to_string().contains("找不到结构类型 MissingStruct"),
        "{error}"
    );

    let bad_array = format!(
        r#"{BASE_CONFIG}
[[points]]
id = "Trend"
parent = "Process"
browse_name = "Trend"
display_name = "趋势"
data_type = "double_array"
initial_value = []
access = "read_only"
[points.dtsp]
id = "line.trend"
"#
    );
    let error = DtspMapping::from_points(&parse(&bad_array)).expect_err("空数组应报错");
    assert!(
        error.to_string().contains("initial_value 不能为空"),
        "{error}"
    );
}

#[test]
fn rejects_nested_struct_cycle_while_building_contract() {
    let content = r#"[[struct_types]]
id = "LoopA"
display_name = "A"
fields = [
  { name = "next", data_type = "structure", struct_type = "LoopB" },
]

[[struct_types]]
id = "LoopB"
display_name = "B"
fields = [
  { name = "back", data_type = "structure", struct_type = "LoopA" },
]

[[points]]
id = "Loop"
parent = "Process"
browse_name = "Loop"
display_name = "Loop"
data_type = "structure"
struct_type = "LoopA"
initial_value = { next = { back = { next = { back = { next = {} } } } } }
access = "read_only"
[points.dtsp]
id = "loop"
"#;
    let error = DtspMapping::from_points(&parse(content)).expect_err("循环结构定义应报错");
    assert!(error.to_string().contains("嵌套循环引用"), "{error}");
}

#[test]
fn mapping_spec_keeps_read_only_setpoint_non_writable() {
    let content = format!(
        r#"{BASE_CONFIG}
[[points]]
id = "ReadOnlySetpoint"
parent = "Process"
browse_name = "ReadOnlySetpoint"
display_name = "只读设定值"
point_kind = "setpoint"
data_type = "double"
initial_value = 1.0
access = "read_only"
[points.dtsp]
id = "line.readonly_setpoint"
"#
    );
    let mapping = DtspMapping::from_points(&parse(&content)).expect("应映射");
    let spec = mapping
        .get_by_dtsp_id("line.readonly_setpoint")
        .expect("应找到规格");
    assert_eq!(spec.access, AccessLevel::READ_ONLY);
    assert!(!spec.writable);
    assert!(!spec.is_writable());
    assert_eq!(spec.value, DtspValueSpec::Double);
}

#[test]
fn structure_field_rank_and_nested_enum_are_encoded() {
    let content = format!(
        r#"{BASE_CONFIG}
[[points]]
id = "Device"
parent = "Process"
browse_name = "Device"
display_name = "设备"
data_type = "structure"
struct_type = "Outer"
access = "read_only"
[points.initial_value]
inner = {{ flag = true, samples = [] }}
inner_list = []
mode = "Idle"
[points.dtsp]
id = "line.device"
"#
    );
    let config = parse(&content);
    assert_eq!(
        config
            .points
            .iter()
            .find(|point| point.id == "Device")
            .map(|point| point.data_type),
        Some(PointDataType::Structure)
    );
    let mapping = DtspMapping::from_points(&config).expect("结构规格应允许空的结构字段数组配置");
    let device = mapping.get_by_dtsp_id("line.device").expect("应找到规格");
    let DtspValueSpec::Structure(outer) = &device.value else {
        panic!("应映射为 Structure");
    };
    let inner_list = outer
        .fields
        .iter()
        .find(|field| field.name == "inner_list")
        .expect("应包含结构数组字段");
    assert!(matches!(
        inner_list.value,
        DtspFieldValueSpec::StructureArray(_)
    ));
    let inner = outer
        .fields
        .iter()
        .find(|field| field.name == "inner")
        .expect("应包含嵌套结构字段");
    assert!(matches!(inner.value, DtspFieldValueSpec::Structure(_)));
    let mode = outer
        .fields
        .iter()
        .find(|field| field.name == "mode")
        .expect("应包含枚举字段");
    let DtspFieldValueSpec::Enum(mode_spec) = &mode.value else {
        panic!("mode 应为 Enum");
    };
    assert_eq!(mode_spec.enum_type, "Mode");
    assert_eq!(mode_spec.values, BTreeSet::from([0, 1]));
}
#[test]
fn documented_dtsp_sample_builds_contract() {
    let raw: PointsConfig = toml::from_str(include_str!("../../../docs/dtsp_points_sample.toml"))
        .expect("文档 DTSP 样例应能解析");
    let expanded = raw.expand_structs().expect("文档样例应能展开结构语法糖");
    validate_points(&expanded).expect("文档样例应通过配置校验");

    let mapping = DtspMapping::from_points(&expanded).expect("文档样例应能构建 DTSP 映射");
    let mapped_in_config = expanded
        .points
        .iter()
        .filter(|point| point.dtsp.is_some())
        .count();
    assert_eq!(mapping.len(), mapped_in_config);
    assert!(mapping.len() >= 15);

    let diagnostics = mapping
        .get_by_dtsp_id("line1.valve.diagnostics")
        .expect("自定义 Structure 点位应出现在映射中");
    let DtspValueSpec::Structure(spec) = &diagnostics.value else {
        panic!("ValveDiagnostics 应映射为 Structure");
    };
    assert_eq!(spec.struct_type, "ValveDiagnosticsType");
    assert_eq!(spec.fields.len(), 3);
}

#[test]
fn struct_sugar_rejects_point_level_dtsp_instead_of_silently_dropping() {
    let raw: PointsConfig = toml::from_str(
        r#"
[[points]]
id = "Motor"
parent = "Process"
browse_name = "Motor"
display_name = "电机"
point_kind = "telemetry"
data_type = "struct"
access = "read_only"

[points.dtsp]
id = "line1.motor"

[[points.struct.fields]]
id = "Speed"
display_name = "转速"
point_kind = "telemetry"
data_type = "double"
initial_value = 1500.0
access = "read_only"
"#,
    )
    .expect("测试配置应能解析");

    let error = raw
        .expand_structs()
        .expect_err("结构体点位级 dtsp 应显式拒绝");
    assert!(
        error.contains("结构体不支持点位级 dtsp"),
        "错误信息: {error}"
    );
}
