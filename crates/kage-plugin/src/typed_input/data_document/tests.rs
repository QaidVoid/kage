use std::collections::BTreeMap;

use serde::Deserialize;

use super::*;

/// The exact compiler value, which the production read must agree to accept.
fn read_value(class: &Class, path: &Path) -> Result<Value, Error> {
    let text = class.existing(path)?.ok_or(Error::Storage)?;
    let value = class.decode(parent(path)?, &text);
    assert_eq!(class.read::<IgnoredAny>(path).is_ok(), value.is_ok());
    value
}

fn record<const N: usize>(name: &str, fields: [(&str, Value); N]) -> Value {
    Value::Struct {
        name: name.into(),
        fields: fields.into_iter().map(|(k, v)| (k.into(), v)).collect(),
    }
}

fn example(field: &str, value: Value) -> Value {
    record("Example", [("schema", Value::Int(1)), (field, value)])
}

fn text_value(text: &str) -> Value {
    example("text", Value::Str(text.into()))
}

fn variant(ty: &str, name: &str, payload: Option<(&str, i64)>) -> Value {
    Value::Variant {
        ty: ty.into(),
        name: name.into(),
        fields: payload.map(|(k, n)| vec![(k.into(), Value::Int(n))]),
    }
}

const CLASS: Class = Class::new(
    "example",
    "struct Example { schema: Int, text: Str }",
    "Example",
    1,
    false,
);

#[test]
fn rewriting_a_document_keeps_identical_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("value.stav");
    let fields = text_value("quoted \"text\"");
    CLASS.write(&path, &fields).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        read_value(&CLASS, &path).unwrap().get("text"),
        Some(&Value::Str("quoted \"text\"".into()))
    );
    CLASS.write(&path, &fields).unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn thousands_of_small_records_round_trip_with_identical_bytes() {
    let class = Class {
        schema: "struct Entry { id: Int, name: Str }\nstruct Example { schema: Int, entries: List<Entry> }",
        ..CLASS
    };
    let entries: Vec<_> = (0..2000)
        .map(|id| {
            record(
                "Entry",
                [
                    ("id", Value::Int(id)),
                    (
                        "name",
                        Value::Str(format!("record-{id:04}-{}", "x".repeat(68))),
                    ),
                ],
            )
        })
        .collect();
    let fields = example("entries", Value::List(entries));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.stav");
    class.write(&path, &fields).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert!(
        (245 * 1024..=class.limit).contains(&bytes.len()),
        "{}",
        bytes.len()
    );
    assert_eq!(read_value(&class, &path).unwrap(), fields);
    class.write(&path, &fields).unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn expressions_and_wrong_types_are_refused_without_replacing_the_source() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("value.stav");
    for body in [
        "import \"./other.stav\" as other\ntext = \"literal\"",
        "let a = \"literal\"\ntext = a",
        "fn f() -> Str = \"literal\"\ntext = \"literal\"",
        "text = lower(\"UPPER\")",
        "text = \"value #{1}\"",
        "text = fn(x: Str) -> x",
        "text = 7",
        "text = ./relative",
        "schema = 0",
        "text = absent",
        "text = Other.X",
    ] {
        let text = format!("schema = 1\n{body}\n");
        fs::write(&path, &text).unwrap();
        assert!(
            matches!(CLASS.read::<IgnoredAny>(&path), Err(Error::Invalid(_))),
            "{body}"
        );
        assert!(matches!(
            CLASS.write(&path, &text_value("ok")),
            Err(Error::Invalid(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn newer_data_survives_reads_and_refreshes_of_either_class() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("value.stav");
    for text in ["schema = 2\nfuture = 1", "#! edition 2\nschema = 1"] {
        fs::write(&path, text).unwrap();
        for rebuildable in [false, true] {
            let class = Class {
                rebuildable,
                ..CLASS
            };
            assert!(matches!(class.read::<IgnoredAny>(&path), Err(Error::Newer)));
            assert!(matches!(
                class.write(&path, &text_value("ok")),
                Err(Error::Newer)
            ));
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }
}

#[test]
fn only_a_successful_refresh_replaces_corrupt_rebuildable_data() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("value.stav");
    let class = Class {
        rebuildable: true,
        ..CLASS
    };
    fs::write(&path, [0xff]).unwrap();
    assert!(matches!(
        class.read::<IgnoredAny>(&path),
        Err(Error::Invalid(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), [0xff]);
    assert!(matches!(
        CLASS.write(&path, &text_value("ok")),
        Err(Error::Invalid(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), [0xff]);
    class.write(&path, &text_value("ok")).unwrap();
    assert_eq!(
        read_value(&class, &path).unwrap().get("text"),
        Some(&Value::Str("ok".into()))
    );
}

#[test]
fn one_byte_over_the_limit_refuses_input_and_leaves_the_previous_output_readable() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("value.stav");
    CLASS.write(&path, &text_value("a")).unwrap();
    let bytes = fs::read(&path).unwrap();
    let class = Class {
        limit: bytes.len(),
        ..CLASS
    };
    assert!(matches!(
        class.write(&path, &text_value("ab")),
        Err(Error::Size)
    ));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    read_value(&class, &path).unwrap();
    fs::write(&path, vec![0xff; bytes.len() + 1]).unwrap();
    assert!(matches!(class.read::<IgnoredAny>(&path), Err(Error::Size)));
}

#[test]
fn all_scalar_literal_shapes_round_trip_with_identical_bytes() {
    let class = Class {
        schema: "struct Example { schema: Int, on: Bool, count: Int, ratio: Float, text: Str, bytes: Bytes, maybe: Option<Str> }",
        ..CLASS
    };
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("value.stav");
    for maybe in [Value::None, Value::Str("set".into())] {
        let fields = record(
            "Example",
            [
                ("schema", Value::Int(1)),
                ("on", Value::Bool(true)),
                ("count", Value::Int(-123)),
                ("ratio", Value::Float(1.125)),
                ("text", Value::Str("hello".into())),
                ("bytes", Value::Bytes(vec![0, 255])),
                ("maybe", maybe.clone()),
            ],
        );
        class.write(&path, &fields).unwrap();
        let bytes = fs::read(&path).unwrap();
        let value = read_value(&class, &path).unwrap();
        assert_eq!(value.get("bytes"), Some(&Value::Bytes(vec![0, 255])));
        assert_eq!(value.get("count"), Some(&Value::Int(-123)));
        assert_eq!(value.get("on"), Some(&Value::Bool(true)));
        assert_eq!(value.get("text"), Some(&Value::Str("hello".into())));
        assert_eq!(value.get("ratio"), Some(&Value::Float(1.125)));
        assert_eq!(value.get("maybe"), Some(&maybe));
        class.write(&path, &fields).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn all_declared_field_shapes_round_trip_through_the_file_with_identical_bytes() {
    const SHAPES: Class = Class {
        schema: "struct Child { title: Str }\ntype Choice = left | right(amount: Int)\nstruct Shapes { schema: Int, enabled: Bool, count: Int, ratio: Float, title: Str, bytes: Bytes, location: Path, list: List<Int>, map: Map<Str, Int>, child: Child, optional: Option<Str>, choice: Choice, empty_choice: Choice }",
        root: "Shapes",
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shapes.stav");
    let fields = record(
        "Shapes",
        [
            ("schema", Value::Int(1)),
            ("enabled", Value::Bool(true)),
            ("count", Value::Int(10)),
            ("ratio", Value::Float(1.25)),
            ("title", Value::Str("title".into())),
            ("bytes", Value::Bytes(vec![0, 255])),
            (
                "location",
                Value::Path {
                    root: dir.path().into(),
                    rel: "data/input".into(),
                },
            ),
            ("list", Value::List(vec![Value::Int(2), Value::Int(3)])),
            (
                "map",
                Value::Map(vec![
                    ("a".into(), Value::Int(1)),
                    ("b".into(), Value::Int(2)),
                ]),
            ),
            (
                "child",
                record("Child", [("title", Value::Str("nested".into()))]),
            ),
            ("optional", Value::None),
            ("choice", variant("Choice", "right", Some(("amount", 7)))),
            ("empty_choice", variant("Choice", "left", None)),
        ],
    );
    SHAPES.write(&path, &fields).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(read_value(&SHAPES, &path).unwrap(), fields);
    SHAPES.write(&path, &fields).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn reader_refuses_non_data_expressions_without_modifying_the_file() {
    let class = Class {
        schema: "type Choice = left | right(amount: Int)\nstruct Example { schema: Int, choice: Choice }",
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for expr in [
        "toJson(1)",
        "unknown(1)",
        "exact(left, left)",
        "exact()",
        r#"path("./#{1}")"#,
        "path(1)",
        "path",
        "exact",
        "lowercase",
        "undeclaredVariant",
        "undeclaredVariant(amount = 1)",
        "Other.X",
        "Other.right(amount = 1)",
        "Choice.method()",
        "Choice?.left",
        "Choice.right(amount = len([1]))",
        "left.method()",
        "exact(right(amount = len([1])))",
    ] {
        let text = format!("schema = 1\nchoice = {expr}\n");
        fs::write(&path, &text).unwrap();
        let Err(Error::Invalid(diagnostics)) = class.read::<IgnoredAny>(&path) else {
            panic!("expected a syntax refusal for {expr}");
        };
        assert!(
            diagnostics
                .iter()
                .any(|d| matches!(d.diagnostic.code, "data-only" | "literal-required")),
            "{expr}: {diagnostics}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn reader_accepts_declared_struct_literals_and_struct_field_blocks() {
    let class = Class {
        schema: "struct Child { count: Int }\nstruct Example { schema: Int, child: Child }",
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for child in ["child = Child { count = -2 }", "child { count = -2 }"] {
        fs::write(&path, format!("schema = 1\n{child}\n")).unwrap();
        let value = read_value(&class, &path).unwrap();
        assert_eq!(
            value.get("child").unwrap().get("count"),
            Some(&Value::Int(-2))
        );
    }
}

#[test]
fn a_declared_variant_spelling_does_not_enable_a_builtin_call() {
    let class = Class {
        schema: "type Choice = left | len(value: Str)\nstruct Example { schema: Int, count: Int }",
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let text = "schema = 1\ncount = len(\"one\")\n";
    fs::write(&path, text).unwrap();
    let Err(Error::Invalid(diagnostics)) = class.read::<IgnoredAny>(&path) else {
        panic!("expected the built-in call to be refused");
    };
    assert!(
        diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "literal-required"),
        "{diagnostics}"
    );
    assert_eq!(fs::read_to_string(path).unwrap(), text);
}

#[test]
fn no_class_reads_a_document_one_byte_over_the_shared_4_mib_limit() {
    use std::io::Seek;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let mut text = String::from("schema = 1\ntext = \"valid\"\n");
    text.extend(std::iter::repeat_n(' ', 4 * 1024 * 1024 - text.len()));
    let raised = Class {
        limit: usize::MAX,
        ..CLASS
    };
    fs::write(&path, &text).unwrap();
    for class in [CLASS, raised] {
        class.read::<IgnoredAny>(&path).unwrap();
    }

    text.push(' ');
    fs::write(&path, &text).unwrap();
    for class in [CLASS, raised] {
        let mut file = File::open(&path).unwrap();
        assert!(matches!(
            class.read_file(file.try_clone().unwrap()),
            Err(Error::Size)
        ));
        assert_eq!(file.stream_position().unwrap(), 0);
        assert!(matches!(class.read::<IgnoredAny>(&path), Err(Error::Size)));
    }
    assert!(fs::read(path).unwrap() == text.as_bytes());
}

#[test]
fn ambiguous_variants_round_trip_with_their_qualified_names() {
    for (schema, fields, qualified_body) in [
        (
            "type Location = path(n: Int) | missing\nstruct Example { schema: Int, location: Location }",
            example("location", variant("Location", "path", Some(("n", 1)))),
            "location = Location.path(n = 1)",
        ),
        (
            "type First = same(n: Int) | empty\ntype Second = same | missing\nstruct Example { schema: Int, a: First, b: Second }",
            record(
                "Example",
                [
                    ("schema", Value::Int(1)),
                    ("a", variant("First", "same", Some(("n", 42)))),
                    ("b", variant("Second", "same", None)),
                ],
            ),
            "a = First.same(n = 42)\nb = Second.same",
        ),
    ] {
        let class = Class { schema, ..CLASS };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("value.stav");
        class.write(&path, &fields).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(read_value(&class, &path).unwrap(), fields);
        class.write(&path, &fields).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        fs::write(&path, format!("schema = 1\n{qualified_body}\n")).unwrap();
        assert_eq!(read_value(&class, &path).unwrap(), fields);
    }
}

#[test]
fn writing_requires_a_complete_root_of_the_declared_type() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for value in [
        Value::Int(1),
        record("Example", [("schema", Value::Int(1))]),
        example("text", Value::Bool(true)),
    ] {
        assert!(matches!(CLASS.write(&path, &value), Err(Error::Invalid(_))));
        assert!(!path.exists());
    }
}

#[cfg(unix)]
#[test]
fn a_symlink_lock_cannot_replace_the_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let original = b"schema = 1\ntext = \"old\"\n";
    fs::write(&path, original).unwrap();
    std::os::unix::fs::symlink(&path, dir.path().join("value.stav.lock")).unwrap();
    assert!(matches!(
        CLASS.write(&path, &text_value("new")),
        Err(Error::Storage)
    ));
    assert_eq!(fs::read(path).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn a_dangling_symlink_lock_cannot_create_the_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    std::os::unix::fs::symlink(&path, dir.path().join("value.stav.lock")).unwrap();
    assert!(matches!(
        CLASS.write(&path, &text_value("new")),
        Err(Error::Storage)
    ));
    assert_eq!(
        fs::symlink_metadata(path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

#[cfg(unix)]
#[test]
fn a_document_linked_to_its_absent_lock_is_not_created() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let lock = dir.path().join("value.stav.lock");
    std::os::unix::fs::symlink(&lock, &path).unwrap();
    assert!(matches!(
        CLASS.write(&path, &text_value("new")),
        Err(Error::Storage)
    ));
    assert!(
        fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::symlink_metadata(lock).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

#[cfg(unix)]
#[test]
fn a_hard_link_lock_cannot_replace_the_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let original = b"schema = 1\ntext = \"old\"\n";
    fs::write(&path, original).unwrap();
    fs::hard_link(&path, dir.path().join("value.stav.lock")).unwrap();
    assert!(matches!(
        CLASS.write(&path, &text_value("new")),
        Err(Error::Storage)
    ));
    assert_eq!(fs::read(path).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn replacing_a_document_sets_mode_0600() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    fs::write(&path, "schema = 1\ntext = \"old\"\n").unwrap();
    CLASS.write(&path, &text_value("new")).unwrap();
    assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o600);
}

const INTEGER: Class = Class {
    schema: "struct Example { schema: Int, n: Int }",
    ..CLASS
};

#[test]
fn minimum_integer_round_trips_with_identical_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let value = example("n", Value::Int(i64::MIN));
    INTEGER.write(&path, &value).unwrap();
    let bytes = fs::read(&path).unwrap();
    let decoded = read_value(&INTEGER, &path).unwrap();
    assert_eq!(decoded, value);
    INTEGER.write(&path, &decoded).unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn the_smallest_and_largest_integers_read_without_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    for n in ["(-9223372036854775807 - 1)", "9223372036854775807"] {
        let text = format!("schema = 1\nn = {n}\n");
        let direct = INTEGER.direct::<IgnoredAny>(dir.path(), &text);
        assert!(matches!(direct, Some(Ok(_))), "{n}");
    }
}

#[test]
fn strings_that_look_like_refused_tokens_read_without_evaluation() {
    #[derive(Deserialize)]
    struct Example {
        text: String,
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for content in [
        "9223372036854775807-orders",
        "( - 9223372036854775807 - 1)",
        "FnName",
        "a \"FnName\" = 9223372036854775807 - 1",
    ] {
        CLASS.write(&path, &text_value(content)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let Some(Ok(value)) = CLASS.direct::<Example>(dir.path(), &text) else {
            panic!("expected a direct read of {content}");
        };
        assert_eq!(value.text, content);
        assert_eq!(CLASS.read::<Example>(&path).unwrap().text, content);
    }
}

#[test]
fn a_string_does_not_hide_another_spelling_of_the_smallest_integer() {
    let class = Class {
        schema: "struct Example { schema: Int, text: Str, n: Int }",
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for (n, valid) in [
        ("(-9223372036854775807 - 1)", true),
        ("(-9223372036854775807  - 1)", false),
        ("(-9223372036854775807\n- 1)", false),
    ] {
        let text = format!("schema = 1\ntext = \"9223372036854775807-orders\"\nn = {n}\n");
        fs::write(&path, &text).unwrap();
        let direct = class.direct::<IgnoredAny>(dir.path(), &text);
        assert_eq!(direct.is_some(), valid, "{n}");
        match class.read::<IgnoredAny>(&path) {
            Ok(_) => assert!(valid, "{n}"),
            Err(error) => assert!(!valid && matches!(error, Error::Invalid(_)), "{n}"),
        }
    }
}

#[test]
fn a_field_named_like_a_function_reference_is_refused_on_read_and_write() {
    let class = Class {
        schema: "struct Example { schema: Int, FnName: Str }",
        ..CLASS
    };
    let refused = |result: Result<(), Error>| {
        let Err(Error::Invalid(diagnostics)) = result else {
            panic!("expected a refusal");
        };
        assert!(
            diagnostics
                .iter()
                .any(|d| d.diagnostic.code == "handler-role"),
            "{diagnostics}"
        );
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for text in [
        "schema = 1\nFnName = \"x\"\n",
        "schema = 1\nFnName = \"x\" # edited\n",
    ] {
        fs::write(&path, text).unwrap();
        refused(class.read::<IgnoredAny>(&path).map(drop));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
    fs::remove_file(&path).unwrap();
    refused(class.write(&path, &example("FnName", Value::Str("x".into()))));
    assert!(!path.exists());
}

#[test]
fn other_parenthesized_expressions_are_refused_without_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for expr in [
        "(1)",
        "(2 - 1)",
        "(-9223372036854775807 - 0x1)",
        "(-9223372036854775807 - 1 # comment\n)",
        "(-9223372036854775807  - 1)",
        "( - 9223372036854775807 - 1)",
    ] {
        let text = format!("schema = 1\nn = {expr}\n");
        fs::write(&path, &text).unwrap();
        assert!(matches!(
            INTEGER.read::<IgnoredAny>(&path),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            INTEGER.write(&path, &example("n", Value::Int(2))),
            Err(Error::Invalid(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn twenty_four_nested_lists_round_trip_in_a_data_document() {
    let schema = format!(
        "struct Child {{ items: {}Int{} }}\nstruct Example {{ schema: Int, child: Child }}",
        "List<".repeat(24),
        ">".repeat(24)
    );
    let class = Class {
        schema: schema.leak(),
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let nested = (0..24).fold(Value::Int(3), |v, _| Value::List(vec![v]));
    let value = example("child", record("Child", [("items", nested)]));
    class.write(&path, &value).unwrap();
    assert_eq!(read_value(&class, &path).unwrap(), value);
}

#[derive(Debug, PartialEq, Deserialize)]
struct Catalog {
    schema: i64,
    items: BTreeMap<String, Item>,
    note: Option<String>,
}

#[derive(Debug, PartialEq, Deserialize)]
struct Item {
    tags: Vec<String>,
    kind: Kind,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Plain,
    Sized { amount: i64 },
}

#[test]
fn a_written_document_reads_into_a_rust_type_without_evaluation() {
    let class = Class {
        schema: "type Kind = plain | sized(amount: Int)\nstruct Item { tags: List<Str>, kind: Kind }\nstruct Catalog { schema: Int, items: Map<Str, Item>, note: Option<Str> }",
        root: "Catalog",
        ..CLASS
    };
    let item = |tag: &str, kind| {
        let tags = Value::List(vec![Value::Str(tag.into())]);
        record("Item", [("tags", tags), ("kind", kind)])
    };
    let value = record(
        "Catalog",
        [
            ("schema", Value::Int(1)),
            (
                "items",
                Value::Map(vec![
                    ("a".into(), item("x", variant("Kind", "plain", None))),
                    (
                        "b".into(),
                        item("y", variant("Kind", "sized", Some(("amount", 7)))),
                    ),
                ]),
            ),
            ("note", Value::None),
        ],
    );
    let expected = Catalog {
        schema: 1,
        items: BTreeMap::from([
            (
                "a".into(),
                Item {
                    tags: vec!["x".into()],
                    kind: Kind::Plain,
                },
            ),
            (
                "b".into(),
                Item {
                    tags: vec!["y".into()],
                    kind: Kind::Sized { amount: 7 },
                },
            ),
        ]),
        note: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    class.write(&path, &value).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let direct = class.direct::<Catalog>(dir.path(), &text);
    assert_eq!(direct.unwrap().unwrap(), expected);
    assert_eq!(class.read::<Catalog>(&path).unwrap(), expected);

    let edited = format!("{text}# edited\n");
    assert!(class.direct::<Catalog>(dir.path(), &edited).is_none());
    fs::write(&path, edited).unwrap();
    assert_eq!(class.read::<Catalog>(&path).unwrap(), expected);
}

#[test]
fn valid_documents_in_another_form_still_read_into_a_rust_type() {
    #[derive(Debug, PartialEq, Deserialize)]
    struct Child {
        count: i64,
    }
    #[derive(Debug, PartialEq, Deserialize)]
    struct Example {
        title: String,
        child: Child,
    }
    let class = Class {
        schema: "struct Child { count: Int }\nstruct Example { schema: Int, title: Str, child: Child }",
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for text in [
        "schema = 1\ntitle = \"a\"\nchild { count = 2 }\n",
        "schema = 1\ntitle = \"a\"\nchild = Child { count = 2 }\n",
        "schema = 1 # current\ntitle = \"a\"\nchild { count = 2 }\n",
        "schema = 0x1\ntitle = \"a\"\nchild { count = 2 }\n",
        "child { count = 2 }\ntitle = \"a\"\nschema = 1\n",
    ] {
        fs::write(&path, text).unwrap();
        assert_eq!(
            class.read::<Example>(&path).unwrap(),
            Example {
                title: "a".into(),
                child: Child { count: 2 },
            },
            "{text}"
        );
    }
}

#[test]
fn a_path_field_reads_into_a_path_below_the_document_directory() {
    #[derive(Deserialize)]
    struct Example {
        location: PathBuf,
    }
    let class = Class {
        schema: "struct Example { schema: Int, location: Path }",
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let location = Value::Path {
        root: dir.path().into(),
        rel: "data/input".into(),
    };
    class.write(&path, &example("location", location)).unwrap();
    assert_eq!(
        class.read::<Example>(&path).unwrap().location,
        dir.path().join("data/input")
    );
}

#[test]
fn a_newer_version_with_the_same_shape_is_never_read_or_replaced() {
    let class = Class {
        rebuildable: true,
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for text in [
        "schema = 2\ntext = \"old\"\n",
        "schema    = 2\ntext = \"old\"\n",
        "schema = 0x2\ntext = \"old\"\n",
        "schema = 2 # next\ntext = \"old\"\n",
        "text = \"old\"\nschema = 2\n",
        "schema = 1\ntext = \"old\"\nschema = 2\n",
        "#! edition 2\nschema = 1\ntext = \"old\"\n",
    ] {
        fs::write(&path, text).unwrap();
        assert!(
            matches!(class.read::<IgnoredAny>(&path), Err(Error::Newer)),
            "{text}"
        );
        assert!(
            matches!(class.write(&path, &text_value("new")), Err(Error::Newer)),
            "{text}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn a_newer_version_survives_a_refresh_when_the_rest_of_the_document_is_invalid() {
    let class = Class {
        rebuildable: true,
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let documents: [&[u8]; 14] = [
        b"schema = 2\ntext = \"unfinished",
        b"schema = 0x2\ntext = \"unfinished",
        b"\"schema\" = 2\ntext = [",
        b"schema = 2\r\ntext = \"old\"\r\n",
        b"\xef\xbb\xbfschema = 2\ntext = \"old\"\n",
        b"schema = 99999999999999999999\ntext = \"old\"\n",
        b"text = \"unfinished\nschema = 2\n",
        b"schema = 0\nschema = 2\ntext = \"old\"\n",
        b"schema = \"1\"\nschema = 2\ntext = \"old\"\n",
        b"schema = 1\nschema = 2\ntext = \"unfinished",
        b"#! edition x\nschema = 2\ntext = \"old\"\n",
        b"schema = 2\ntext = \"\xff\"\n",
        b"schema = 0\n\"schema\" = 0b10\ntext = \"\xff\"\n",
        b"#! edition 2\nschema = 1\ntext = \"\xff\"\n",
    ];
    for bytes in documents {
        let shown = bytes.escape_ascii();
        fs::write(&path, bytes).unwrap();
        assert!(
            matches!(class.read::<IgnoredAny>(&path), Err(Error::Newer)),
            "{shown}"
        );
        assert!(
            matches!(class.write(&path, &text_value("new")), Err(Error::Newer)),
            "{shown}"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes, "{shown}");
    }
}

#[test]
fn a_refresh_replaces_invalid_documents_that_declare_no_newer_version() {
    let class = Class {
        rebuildable: true,
        ..CLASS
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    let documents: [&[u8]; 7] = [
        b"schema = 1\ntext = \"unfinished",
        b"schema = 1\ntext = \"\xff\"\n",
        b"schema = 0\ntext = \"old\"\n",
        b"schema = 1\ntext = \"schema = 2\" + \n",
        b"schema = 1\n# schema = 2\ntext = \"\xff\"\n",
        b"schema = 1\nother {\n  schema = 2\n}\n",
        b"schema = 1\nother.schema = 2\n",
    ];
    for bytes in documents {
        let shown = bytes.escape_ascii();
        fs::write(&path, bytes).unwrap();
        assert!(
            matches!(class.read::<IgnoredAny>(&path), Err(Error::Invalid(_))),
            "{shown}"
        );
        class.write(&path, &text_value("new")).unwrap();
        assert_eq!(read_value(&class, &path).unwrap(), text_value("new"));
    }
}

#[test]
fn documents_without_a_current_version_or_valid_data_are_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for text in [
        "",
        "text = \"private\"\n",
        "schema = 0\ntext = \"private\"\n",
        "schema = \"1\"\ntext = \"private\"\n",
        "schema = 1\n",
        "schema = 1\ntext = \"private",
        "schema = 1\ntext = \"private\"\ntext = \"private\"\n",
        "schema = 1\ntext = \"private\"\nother = 1\n",
    ] {
        fs::write(&path, text).unwrap();
        let error = CLASS.read::<IgnoredAny>(&path).unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{text}");
        assert!(!format!("{error} {error:?}").contains("private"));
        assert!(matches!(
            CLASS.write(&path, &text_value("new")),
            Err(Error::Invalid(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn a_rust_type_that_does_not_fit_is_refused_without_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    let direct = |text| CLASS.direct::<BTreeMap<String, i64>>(dir.path(), text);
    assert!(matches!(
        direct("schema = 1\ntext = \"a\"\n"),
        Some(Err(Error::Type))
    ));
    assert!(direct("schema = 1\ntext = 7\n").is_none());
}

#[test]
fn a_rust_type_that_does_not_fit_is_not_reported_as_an_invalid_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value.stav");
    for text in [
        "schema = 1\ntext = \"private\"\n",
        "schema = 1\ntext = \"private\" # edited\n",
    ] {
        fs::write(&path, text).unwrap();
        let error = CLASS.read::<BTreeMap<String, i64>>(&path).unwrap_err();
        assert!(matches!(error, Error::Type), "{text}");
        assert!(!format!("{error} {error:?}").contains("private"));
        CLASS.read::<IgnoredAny>(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}
