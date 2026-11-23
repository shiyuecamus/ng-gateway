//! Generate the protocol and its allocation-bearing field layout from one descriptor set.

use std::{fmt::Write, io, path::PathBuf};

const REPEATED: i32 = 3;
const INT64: i32 = 3;
const STRING: i32 = 9;
const GROUP: i32 = 10;
const MESSAGE: i32 = 11;
const BYTES: i32 = 12;

struct Field {
    tag: u32,
    kind: Kind,
    repeated: bool,
}

#[derive(Clone, Copy)]
enum Kind {
    Buffer,
    Int64,
    Nested(usize),
}

/// Prost boxes singular message fields whose target reaches the enclosing type
/// through singular message edges. Repeated edges already have vector storage.
fn reaches(shapes: &[Vec<Field>], from: usize, target: usize, seen: &mut [bool]) -> bool {
    if from == target {
        return true;
    }
    if std::mem::replace(&mut seen[from], true) {
        return false;
    }
    shapes[from].iter().any(|field| {
        !field.repeated
            && matches!(field.kind, Kind::Nested(child) if reaches(shapes, child, target, seen))
    })
}

fn mark_reachable(shapes: &[Vec<Field>], root: usize, reachable: &mut [bool]) {
    if std::mem::replace(&mut reachable[root], true) {
        return;
    }
    for field in &shapes[root] {
        if let Kind::Nested(child) = field.kind {
            mark_reachable(shapes, child, reachable);
        }
    }
}

fn command_layout(
    names: &[&str],
    shapes: &[Vec<Field>],
    root: usize,
) -> Result<String, std::fmt::Error> {
    let mut output = String::new();
    writeln!(output, "const BASE_COMMAND: usize = {root};")?;
    writeln!(output, "const SHAPES: &[&[Field]] = &[")?;
    let mut slots = 0;
    let mut reachable = vec![false; shapes.len()];
    mark_reachable(shapes, root, &mut reachable);
    for (index, fields) in shapes.iter().enumerate() {
        if !reachable[index] {
            writeln!(output, "    &[],")?;
            continue;
        }
        writeln!(output, "    &[")?;
        let mut repeated_slot = 0;
        for field in fields {
            let (wire, width) = match field.kind {
                Kind::Buffer => ("WireField::Buffer".to_owned(), "String".to_owned()),
                Kind::Int64 => ("WireField::Int64".to_owned(), "i64".to_owned()),
                Kind::Nested(child) => {
                    let width = format!("crate::message::proto::{}", names[child]);
                    let boxed = !field.repeated
                        && reaches(shapes, child, index, &mut vec![false; shapes.len()]);
                    let box_bytes = if boxed {
                        format!("std::mem::size_of::<{width}>()")
                    } else {
                        "0".to_owned()
                    };
                    (
                        format!("WireField::Nested {{ child: {child}, box_bytes: {box_bytes} }}"),
                        width,
                    )
                }
            };
            let repeated = if field.repeated {
                let result = format!("Some(({repeated_slot}, std::mem::size_of::<{width}>()))");
                repeated_slot += 1;
                result
            } else {
                "None".to_owned()
            };
            writeln!(
                output,
                "        Field {{ tag: {}, wire: {wire}, repeated: {repeated} }},",
                field.tag
            )?;
        }
        slots = slots.max(repeated_slot);
        writeln!(output, "    ],")?;
    }
    writeln!(output, "];")?;
    writeln!(output, "const REPEATED_SLOTS: usize = {slots};")?;
    Ok(output)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=PulsarApi.proto");
    println!("cargo:rerun-if-changed=build.rs");
    let mut config = prost_build::Config::new();
    #[cfg(feature = "protobuf-src")]
    config.protoc_executable(protobuf_src::protoc());

    let fds = config.load_fds(&["./PulsarApi.proto"], &["./"])?;
    let [file] = fds.file.as_slice() else {
        return Err(io::Error::other("expected the single Pulsar protocol descriptor").into());
    };
    let names = file
        .message_type
        .iter()
        .map(|message| {
            message
                .name
                .as_deref()
                .ok_or_else(|| io::Error::other("unnamed Pulsar protocol message"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let root = names
        .iter()
        .position(|name| *name == "BaseCommand")
        .ok_or_else(|| io::Error::other("missing BaseCommand descriptor"))?;
    let mut shapes = Vec::with_capacity(names.len());
    for message in &file.message_type {
        if !message.nested_type.is_empty()
            || !message.oneof_decl.is_empty()
            || !message.extension.is_empty()
        {
            return Err(io::Error::other("unsupported Pulsar command layout").into());
        }
        let mut fields = Vec::new();
        for field in &message.field {
            let repeated = field.label() as i32 == REPEATED;
            let kind = match field.r#type() as i32 {
                STRING | BYTES => {
                    if field
                        .default_value
                        .as_deref()
                        .is_some_and(|value| !value.is_empty())
                    {
                        return Err(io::Error::other("nonempty Pulsar buffer default").into());
                    }
                    Kind::Buffer
                }
                MESSAGE => {
                    let name = field.type_name().rsplit('.').next().unwrap_or_default();
                    let child = names
                        .iter()
                        .position(|known| *known == name)
                        .ok_or_else(|| io::Error::other("unknown Pulsar command field type"))?;
                    Kind::Nested(child)
                }
                INT64 if repeated => Kind::Int64,
                other if repeated || other == GROUP => {
                    return Err(
                        io::Error::other("unsupported repeated Pulsar command field").into(),
                    );
                }
                _ => continue,
            };
            fields.push(Field {
                tag: u32::try_from(field.number())?,
                kind,
                repeated,
            });
        }
        fields.sort_by_key(|field| field.tag);
        shapes.push(fields);
    }
    let layout = command_layout(&names, &shapes, root)?;
    config.compile_fds(fds)?;
    let output = std::env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("missing Pulsar build output directory"))?;
    std::fs::write(output.join("pulsar.command_capacity.rs"), layout)?;
    Ok(())
}
