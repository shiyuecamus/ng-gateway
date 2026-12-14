//! Compare actual C and Rust representations, including every callback signature.
use super::cargo;
use crate::workspace_root;
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::Ident;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};
use syn::{GenericArgument, Item, PathArguments, PointerMutability, ReturnType, Type, Visibility};

pub(super) fn digest(path: &Path) -> AnyhowResult<String> {
    let mut hash = Sha256::new();
    let mut file = File::open(path)?;
    let mut block = [0u8; 65536];
    loop {
        let len = file.read(&mut block)?;
        if len == 0 {
            break;
        }
        hash.update(&block[..len]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn execute(cmd: &mut Command) -> AnyhowResult<String> {
    let output = cmd.output().with_context(|| format!("Launch {cmd:?}"))?;
    ensure!(
        output.status.success(),
        "{cmd:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn libraries(events: &Path, manifest: &Path) -> AnyhowResult<BTreeSet<PathBuf>> {
    let mut outputs = BTreeSet::new();
    for row in cargo::events(events)? {
        if row["reason"] == "compiler-artifact"
            && row["profile"]["test"] == false
            && row["target"]["name"] == "ng_gateway_sdk"
            && row["manifest_path"].as_str() == manifest.to_str()
        {
            for filename in row["filenames"].as_array().context("SDK filenames")? {
                let path = PathBuf::from(filename.as_str().context("SDK artifact path")?);
                if path.extension().is_some_and(|ext| ext == "rlib") {
                    ensure!(
                        path.is_file() && path.canonicalize()? == path,
                        "Missing or redirected SDK artifact"
                    );
                    ensure!(outputs.insert(path), "Repeated SDK Release library");
                }
            }
        }
    }
    ensure!(!outputs.is_empty(), "Incomplete SDK Cargo evidence");
    Ok(outputs)
}

/// Generate both compiler assertions from a single explicitly supported FFI vocabulary.
fn ffi_type(ty: &Type) -> AnyhowResult<(String, String)> {
    match ty {
        Type::Ptr(pointer) => {
            let (c, rust) = ffi_type(&pointer.elem)?;
            Ok(if matches!(pointer.mutability, PointerMutability::Mut(_)) {
                (format!("{c}*"), format!("*mut {rust}"))
            } else {
                (format!("const {c}*"), format!("*const {rust}"))
            })
        }
        Type::Path(path) => {
            let name = path
                .path
                .get_ident()
                .context("Expected an ABI type")?
                .to_string();
            let c = match name.as_str() {
                "u64" | "u32" | "u16" | "u8" => format!("uint{}_t", &name[1..]),
                "i64" | "i32" | "i16" | "i8" => format!("int{}_t", &name[1..]),
                "f64" => "double".to_owned(),
                "f32" => "float".to_owned(),
                "c_void" => "void".to_owned(),
                value if value.starts_with("Ng") => value.to_owned(),
                _ => anyhow::bail!("Unsupported ABI argument {name}"),
            };
            Ok((c, name))
        }
        _ => anyhow::bail!("Unsupported callback type"),
    }
}

struct Signature {
    c: String,
    rust: String,
}

impl Signature {
    fn parse(ty: &Type) -> AnyhowResult<Self> {
        let Type::FnPtr(callback) = ty else {
            anyhow::bail!("Expected callback pointer")
        };
        ensure!(
            callback.unsafety.is_some()
                && callback.variadic.is_none()
                && callback
                    .abi
                    .as_ref()
                    .and_then(|abi| abi.name.as_ref())
                    .is_some_and(|name| name.value() == "C"),
            "Expected an unsafe non-variadic C callback"
        );
        let mut c = Vec::new();
        let mut rust = Vec::new();
        for arg in &callback.inputs {
            let (ct, rt) = ffi_type(&arg.ty)?;
            c.push(ct);
            rust.push(rt);
        }
        if c.is_empty() {
            c.push("void".to_owned());
        }
        let (cr, rr) = match &callback.output {
            ReturnType::Default => ("void".to_owned(), "()".to_owned()),
            ReturnType::Type(_, ret) => ffi_type(ret)?,
        };
        Ok(Self {
            c: format!("{cr} (*)({})", c.join(",")),
            rust: format!("unsafe extern \"C\" fn({})->{rr}", rust.join(",")),
        })
    }
}

#[derive(Default)]
struct Layout {
    callbacks: BTreeMap<(String, String), Signature>,
    entry: Option<Signature>,
    fields: BTreeMap<String, Vec<String>>,
    codes: BTreeSet<String>,
}

impl Layout {
    fn parse(header: &str, abi: &str) -> AnyhowResult<Self> {
        let mut layout = Self::default();
        for item in syn::parse_file(abi)?.items {
            match item {
                Item::Struct(ty)
                    if matches!(ty.vis, Visibility::Public(_))
                        && ty.ident.to_string().starts_with("Ng") =>
                {
                    ensure!(
                        ty.attrs.iter().any(|attr| attr.path().is_ident("repr")
                            && attr.parse_args::<Ident>().is_ok_and(|id| id == "C")),
                        "{} lacks repr(C)",
                        ty.ident
                    );
                    for field in &ty.fields {
                        ensure!(
                            matches!(field.vis, Visibility::Public(_)) && field.ident.is_some(),
                            "Opaque field in {}",
                            ty.ident
                        );
                        if let Type::Path(path) = &field.ty {
                            if let Some(option) = path
                                .path
                                .segments
                                .last()
                                .filter(|seg| seg.ident == "Option")
                            {
                                let PathArguments::AngleBracketed(params) = &option.arguments
                                else {
                                    anyhow::bail!("Missing callback argument")
                                };
                                let Some(GenericArgument::Type(pointer)) = params.args.first()
                                else {
                                    anyhow::bail!("Missing callback pointer")
                                };
                                let owner = (
                                    ty.ident.to_string(),
                                    field.ident.as_ref().context("Unnamed member")?.to_string(),
                                );
                                ensure!(
                                    layout
                                        .callbacks
                                        .insert(owner, Signature::parse(pointer)?)
                                        .is_none(),
                                    "Repeated callback"
                                );
                            }
                        }
                    }
                    let members = ty
                        .fields
                        .iter()
                        .filter(|f| matches!(f.vis, Visibility::Public(_)))
                        .filter_map(|f| f.ident.as_ref().map(ToString::to_string))
                        .collect();
                    ensure!(
                        layout
                            .fields
                            .insert(ty.ident.to_string(), members)
                            .is_none(),
                        "Duplicate SDK type"
                    );
                }
                Item::Type(alias) if alias.ident == "NgPluginEntryV3" => {
                    ensure!(
                        layout.entry.replace(Signature::parse(&alias.ty)?).is_none(),
                        "Repeated SDK entry"
                    );
                }
                Item::Const(c)
                    if matches!(c.vis, Visibility::Public(_))
                        && c.ident.to_string().starts_with("NG_STATUS_") =>
                {
                    ensure!(
                        matches!(*c.ty,Type::Path(ref p) if p.path.is_ident("u32"))
                            && layout.codes.insert(c.ident.to_string()),
                        "Invalid SDK status declaration"
                    );
                }
                _ => {}
            }
        }
        let types: BTreeSet<_> = header
            .lines()
            .filter_map(|l| l.strip_prefix("} ")?.strip_suffix(';'))
            .filter(|s| s.starts_with("Ng"))
            .collect();
        let codes: BTreeSet<_> = header
            .lines()
            .filter_map(|l| l.strip_prefix("#define ")?.split_whitespace().next())
            .filter(|s| s.starts_with("NG_STATUS_"))
            .collect();
        ensure!(
            !types.is_empty()
                && types
                    .iter()
                    .copied()
                    .eq(layout.fields.keys().map(String::as_str)),
            "C and Rust ABI structures differ"
        );
        ensure!(
            !codes.is_empty()
                && codes
                    .iter()
                    .copied()
                    .eq(layout.codes.iter().map(String::as_str)),
            "C and Rust status codes differ"
        );
        ensure!(
            layout.entry.is_some()
                && !layout.callbacks.is_empty()
                && layout.callbacks.contains_key(&(
                    "NgControlBindingReceiver".to_owned(),
                    "diagnostic".to_owned()
                )),
            "Missing SDK entry or callback"
        );
        Ok(layout)
    }

    fn write_programs(&self, dir: &Path) -> AnyhowResult<()> {
        let mut c = String::from(
            "#include \"ng_gateway_plugin_v3.h\"\n#include <stddef.h>\n#include <stdio.h>\n",
        );
        let mut rust=String::from("use ng_gateway_sdk::ffi::abi::*;\nuse std::{ffi::c_void, mem::{size_of,align_of,offset_of}};\nfn main() {\n");
        let entry = self.entry.as_ref().context("Missing SDK entry")?;
        for expr in ["((NgPluginEntryV3)0)", "(&ng_gateway_plugin_v3)"] {
            writeln!(
                c,
                "_Static_assert(_Generic({expr}, {}: 1, default: 0), \"SDK entry signature\");",
                entry.c
            )?;
        }
        writeln!(rust, "let _:fn(NgPluginEntryV3)->{}=|f|f;", entry.rust)?;
        for ((owner, field), signature) in &self.callbacks {
            writeln!(c,"_Static_assert(_Generic((({owner}*)0)->{field}, {}: 1, default: 0), \"{owner}.{field} callback ABI\");",signature.c)?;
            writeln!(
                rust,
                "let _:fn(&{owner})->Option<{}>=|r|r.{field};",
                signature.rust
            )?;
        }
        c.push_str("int main(void) {\n");
        for (name, fields) in &self.fields {
            writeln!(
                c,
                "printf(\"{name} %zu %zu\",sizeof({name}),_Alignof({name}));"
            )?;
            writeln!(
                rust,
                "print!(\"{name} {{}} {{}}\",size_of::<{name}>(),align_of::<{name}>());"
            )?;
            for member in fields {
                let cname = if name == "NgNsdOriginalIdentity" && member == "namespace" {
                    "namespace_"
                } else {
                    member
                };
                writeln!(c, "printf(\" %zu\",offsetof({name},{cname}));")?;
                writeln!(rust, "print!(\" {{}}\",offset_of!({name},{member}));")?;
            }
            c.push_str("puts(\"\");\n");
            rust.push_str("println!();\n");
        }
        for code in &self.codes {
            writeln!(c, "printf(\"{code} %u\\n\",(unsigned){code});")?;
            writeln!(rust, "println!(\"{code} {{}}\",{code});")?;
        }
        c.push_str("return 0;\n}\n");
        rust.push_str("}\n");
        fs::write(dir.join("layout.c"), c)?;
        fs::write(dir.join("layout.rs"), rust)?;
        Ok(())
    }
}

pub(super) fn run(events: Option<PathBuf>) -> AnyhowResult<()> {
    let root = workspace_root()?;
    let sdk = root.join("ng-gateway-sdk");
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let events = if let Some(p) = events {
        p.canonicalize()?
    } else {
        let p = dir.join("events");
        let status = Command::new("cargo")
            .current_dir(&root)
            .args([
                "build",
                "--locked",
                "--release",
                "-p",
                "ng-gateway-sdk",
                "--message-format=json-render-diagnostics",
            ])
            .stdout(File::create(&p)?)
            .status()?;
        ensure!(status.success(), "SDK compilation failed");
        p
    };
    let header = sdk.join("abi/ng_gateway_plugin_v3.h");
    let abi = sdk.join("src/ffi/abi.rs");
    let libs = libraries(&events, &sdk.join("Cargo.toml"))?;
    let inputs = [&header, &abi, &events]
        .into_iter()
        .chain(&libs)
        .map(|p| Ok((p, digest(p)?)))
        .collect::<AnyhowResult<BTreeMap<_, _>>>()?;
    let layout = Layout::parse(&fs::read_to_string(&header)?, &fs::read_to_string(&abi)?)?;
    layout.write_programs(dir)?;
    execute(
        Command::new("cc")
            .current_dir(dir)
            .args(["-std=c11", "-Wall", "-Werror", "-I"])
            .arg(sdk.join("abi"))
            .args(["layout.c", "-o", "layout-c"]),
    )?;
    let expected = execute(&mut Command::new(dir.join("layout-c")))?;
    let codes: BTreeSet<_> = expected
        .lines()
        .filter(|s| s.starts_with("NG_STATUS_"))
        .filter_map(|s| s.split_whitespace().nth(1))
        .collect();
    ensure!(
        codes.len() == layout.codes.len()
            && expected.lines().count() == layout.fields.len() + codes.len(),
        "Duplicate or missing native ABI values"
    );
    for lib in &libs {
        let parent = lib.parent().context("No library directory")?;
        let deps = if parent.ends_with("deps") {
            parent.to_owned()
        } else {
            parent.join("deps")
        };
        execute(
            Command::new("rustc")
                .current_dir(&root)
                .args([
                    "--edition=2021",
                    "-Dwarnings",
                    "-Cpanic=abort",
                    "-Clto=fat",
                    "-L",
                ])
                .arg(format!("dependency={}", deps.display()))
                .arg("--extern")
                .arg(format!("ng_gateway_sdk={}", lib.display()))
                .arg(dir.join("layout.rs"))
                .arg("-o")
                .arg(dir.join("layout-rust")),
        )?;
        ensure!(
            expected == execute(&mut Command::new(dir.join("layout-rust")))?,
            "C and Rust layout, field offset or status mismatch for {}",
            lib.display()
        );
    }
    for (file, initial) in &inputs {
        ensure!(
            &digest(file)? == initial,
            "ABI input changed: {}",
            file.display()
        );
    }
    let mut hashes = libs.iter().map(|p| &inputs[p]).collect::<Vec<_>>();
    hashes.sort();
    println!(
        "{}",
        json!({"callback_fields":layout.callbacks.len(),"entry_signature":"NgPluginEntryV3","structures":layout.fields.len(),"field_offsets":layout.fields.values().map(Vec::len).sum::<usize>(),"status_codes":codes.len(),"header_sha256":inputs[&header],"rust_abi_sha256":inputs[&abi],"cargo_events_sha256":inputs[&events],"libraries_sha256":hashes})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Signature;
    use anyhow::Result as AnyhowResult;
    #[test]
    fn callbacks_preserve_pointer_direction_and_result_width() -> AnyhowResult<()> {
        let original = Signature::parse(&syn::parse_str(
            "unsafe extern \"C\" fn(*const NgByteSlice, *mut u64) -> u32",
        )?)?;
        assert_eq!(original.c, "uint32_t (*)(const NgByteSlice*,uint64_t*)");
        for changed in [
            "unsafe fn(u32)",
            "extern \"C\" fn(u32)",
            "unsafe extern \"C\" fn(u64, ...)",
            "unsafe extern \"C\" fn(String)",
        ] {
            assert!(Signature::parse(&syn::parse_str(changed)?).is_err());
        }
        Ok(())
    }
}
