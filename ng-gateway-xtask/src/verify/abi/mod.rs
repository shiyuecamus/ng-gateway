//! Compare actual C and Rust representations, including every callback signature.
mod contract;
mod header;
mod surface;

#[cfg(test)]
#[path = "../../../tests/unit/public_abi.rs"]
pub(in crate::verify) mod public_abi;

use self::contract::{c_name, Contract};
use super::{
    cargo, compiler,
    execution::{build_jobs, CommandSpec, RunContext},
    receipts,
};
use crate::{package::native::Target, workspace_root};
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::Ident;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write as _,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};
use syn::{
    Expr, ExprLit, GenericArgument, Item, Lit, PathArguments, PointerMutability, ReturnType, Type,
    Visibility,
};

pub(crate) fn digest(path: &Path) -> AnyhowResult<String> {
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

fn execute(spec: CommandSpec, run: &RunContext, stem: &Path) -> AnyhowResult<String> {
    let result = spec.run(run, stem, &[])?;
    receipts::terminal(
        &stem.with_extension("json"),
        &serde_json::to_value(&result)?,
    )?;
    result.require_success()?;
    Ok(fs::read_to_string(
        result.log.context("Missing probe output")?.path,
    )?)
}

fn compare(expected: &str, observed: &str, library: &Path) -> AnyhowResult<()> {
    let mut c = expected.lines();
    let mut rust = observed.lines();
    loop {
        let left = c.next();
        let right = rust.next();
        ensure!(
            left == right,
            "C/Rust layout or status mismatch for {}: {left:?} versus {right:?}",
            library.display()
        );
        if left.is_none() {
            break;
        }
    }
    ensure!(expected == observed, "ABI output line endings differ");
    Ok(())
}

/// Generate both compiler assertions from a single explicitly supported FFI vocabulary.
fn ffi_type(ty: &Type) -> AnyhowResult<(String, String)> {
    match ty {
        Type::Ptr(pointer) => {
            let (c, rust) = ffi_type(&pointer.elem)?;
            Ok(if matches!(pointer.mutability, PointerMutability::Mut(_)) {
                (format!("{c}*"), format!("*mut {rust}"))
            } else {
                let pointer = if matches!(*pointer.elem, Type::Ptr(_)) {
                    format!("{c} const*")
                } else {
                    format!("const {c}*")
                };
                (pointer, format!("*const {rust}"))
            })
        }
        Type::Array(array) => {
            let (scalar, rust) = ffi_type(&array.elem)?;
            let size = integer(&array.len).context("Expected constant ABI array length")?;
            ensure!(size > 0, "Empty ABI array");
            Ok((format!("{scalar}[{size}]"), format!("[{rust}; {size}]")))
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
        _ => anyhow::bail!("Unsupported native ABI type"),
    }
}

#[derive(Serialize)]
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

fn integer(value: &Expr) -> AnyhowResult<u32> {
    let Expr::Lit(ExprLit {
        lit: Lit::Int(number),
        ..
    }) = value
    else {
        anyhow::bail!("Expected a native integer literal");
    };
    Ok(number.base10_parse()?)
}

#[derive(Default)]
struct Layout {
    callbacks: BTreeMap<(String, String), Signature>,
    entry: Option<Signature>,
    fields: BTreeMap<String, Vec<String>>,
    codes: BTreeMap<String, u32>,
    aliases: BTreeMap<String, (String, String)>,
    members: BTreeMap<(String, String), (String, String)>,
}

impl Layout {
    fn parse(abi: &str) -> AnyhowResult<Self> {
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
                                continue;
                            }
                        }
                        let member = field.ident.as_ref().context("Unnamed member")?.to_string();
                        let ty_name = ty.ident.to_string();
                        let values = ffi_type(&field.ty).with_context(|| {
                            format!("Unsupported native field {ty_name}.{member}")
                        })?;
                        ensure!(
                            layout.members.insert((ty_name, member), values).is_none(),
                            "Repeated ABI member"
                        );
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
                Item::Type(alias) if alias.ident == "NgPluginEntryV4" => {
                    ensure!(
                        layout.entry.replace(Signature::parse(&alias.ty)?).is_none(),
                        "Repeated SDK entry"
                    );
                }
                Item::Type(alias)
                    if matches!(alias.vis, Visibility::Public(_))
                        && alias.ident.to_string().starts_with("Ng") =>
                {
                    ensure!(
                        layout
                            .aliases
                            .insert(alias.ident.to_string(), ffi_type(&alias.ty)?)
                            .is_none(),
                        "Repeated ABI alias"
                    );
                }
                Item::Const(c)
                    if matches!(c.vis, Visibility::Public(_))
                        && c.ident.to_string().starts_with("NG_STATUS_") =>
                {
                    ensure!(
                        matches!(*c.ty,Type::Path(ref p) if p.path.is_ident("u32"))
                            && layout
                                .codes
                                .insert(c.ident.to_string(), integer(&c.expr)?)
                                .is_none(),
                        "Invalid SDK status declaration"
                    );
                }
                _ => {}
            }
        }
        Ok(layout)
    }

    fn write_programs(&self, dir: &Path, approved: &Contract) -> AnyhowResult<()> {
        let mut c = String::from(
            "#include \"ng_gateway_plugin_v4.h\"\n#include <stddef.h>\n#include <stdio.h>\n",
        );
        let mut rust=String::from("use ng_gateway_sdk::ffi::abi::*;\nuse std::{ffi::c_void, mem::{size_of,align_of,offset_of}};\nfn main() {\n");
        let entry = self.entry.as_ref().context("Missing SDK entry")?;
        let alias = &approved.entry.alias;
        let symbol = &approved.entry.name;
        for expr in [format!("(({alias})0)"), format!("(&{symbol})")] {
            writeln!(
                c,
                "_Static_assert(_Generic({expr}, {}: 1, default: 0), \"SDK entry signature\");",
                approved.entry.pointer
            )?;
        }
        writeln!(rust, "let _:fn({alias})->{}=|f|f;", entry.rust)?;
        for (name, kind) in &approved.aliases {
            writeln!(c,"_Static_assert(_Generic(({name}*)0, {kind}*: 1, default: 0), \"{name} ABI alias\");")?;
        }
        for record in &approved.structures {
            let name = &record.name;
            writeln!(c, "_Static_assert(sizeof({name}) == {} && _Alignof({name}) == {}, \"{name} size or alignment\");",record.size,record.alignment)?;
            for field in &record.fields {
                let member = &field.name;
                writeln!(c,"_Static_assert(_Generic(&(({name}*)0)->{member}, {}: 1, default: 0), \"{name}.{member}: expected {}\");",field.address_type(),field.kind)?;
                writeln!(
                    c,
                    "_Static_assert(offsetof({name},{member}) == {}, \"{name}.{member} offset\");",
                    field.offset
                )?;
            }
        }
        for ((owner, field), (_, ty)) in &self.members {
            writeln!(rust, "let _:fn(&{owner})->&{ty}=|r|&r.{field};")?;
        }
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
                let cname = c_name(name, member);
                writeln!(c, "printf(\" {cname}=%zu\",offsetof({name},{cname}));")?;
                writeln!(
                    rust,
                    "print!(\" {cname}={{}}\",offset_of!({name},{member}));"
                )?;
            }
            c.push_str("puts(\"\");\n");
            rust.push_str("println!();\n");
        }
        for code in self.codes.keys() {
            writeln!(c, "printf(\"{code} %u\\n\",(unsigned){code});")?;
            writeln!(rust, "println!(\"{code} {{}}\",{code});")?;
        }
        c.push_str("return 0;\n}\n");
        rust.push_str("}\n");
        fs::write(dir.join("layout.c"), c)?;
        fs::write(dir.join("layout.rs"), rust)?;
        Ok(())
    }

    fn declarations_sha256(&self) -> AnyhowResult<String> {
        // Each UTF-8 row is the public qualified name, a space, and its
        // whitespace-free C type. Status values have their own measured rows.
        let mut rows = String::new();
        for (name, (ty, _)) in &self.aliases {
            writeln!(
                rows,
                "{name} {}",
                ty.split_ascii_whitespace().collect::<String>()
            )?;
        }
        let entry = self.entry.as_ref().context("Missing ABI entry")?;
        writeln!(
            rows,
            "NgPluginEntryV4 {}",
            entry.c.split_ascii_whitespace().collect::<String>()
        )?;
        for (owner, names) in &self.fields {
            for field in names {
                let key = (owner.clone(), field.clone());
                let c = self
                    .callbacks
                    .get(&key)
                    .map(|s| &s.c)
                    .or_else(|| self.members.get(&key).map(|p| &p.0))
                    .context("Missing Rust field type")?;
                writeln!(
                    rows,
                    "{owner}.{} {}",
                    c_name(owner, field),
                    c.split_ascii_whitespace().collect::<String>()
                )?;
            }
        }
        Ok(hex::encode(Sha256::digest(rows.as_bytes())))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    target: String,
    reference_sha256: String,
    structures: usize,
    field_offsets: usize,
    callback_fields: usize,
    status_codes: usize,
    entry_signature: String,
    declarations_sha256: String,
    layout_sha256: String,
    header_sha256: String,
    rust_abi_sha256: String,
    cargo_events_sha256: String,
    libraries_sha256: Vec<String>,
}

/// Reconstruct the declaration set from the review checkout, and the SDK
/// library multiset from the independently selected compiler artifacts.
pub(super) fn inspect(
    root: &Path,
    report: &Value,
    events: &str,
    libraries: &[&str],
    target: Target,
) -> AnyhowResult<()> {
    let record =
        Receipt::deserialize(report).context("Missing or malformed native ABI evidence")?;
    let sdk = root.join("ng-gateway-sdk");
    let header = fs::read_to_string(sdk.join("abi/ng_gateway_plugin_v4.h"))?;
    let rust = fs::read_to_string(sdk.join("src/ffi/abi.rs"))?;
    let approved = Contract::approved(target)?;
    ensure!(
        record.target == target.triple() && record.reference_sha256 == approved.reference_sha256(),
        "Native ABI reference or target differs for {}",
        target.triple()
    );
    ensure!(
        record.cargo_events_sha256 == events
            && !libraries.is_empty()
            && record.libraries_sha256 == libraries
            && record.header_sha256 == hex::encode(Sha256::digest(header.as_bytes()))
            && record.rust_abi_sha256 == hex::encode(Sha256::digest(rust.as_bytes())),
        "Native ABI sources or selected SDK libraries differ"
    );
    let layout = Layout::parse(&rust)?;
    approved
        .check_rust(&layout)
        .with_context(|| format!("Rust ABI for {}", target.triple()))?;
    surface::check(&header, &approved).with_context(|| format!("C ABI for {}", target.triple()))?;
    ensure!(
        record.entry_signature == approved.entry.alias
            && record.structures == layout.fields.len()
            && record.field_offsets == layout.fields.values().map(Vec::len).sum::<usize>()
            && record.callback_fields == layout.callbacks.len()
            && record.status_codes == layout.codes.len()
            && record.declarations_sha256 == layout.declarations_sha256()?
            && record.layout_sha256
                == hex::encode(Sha256::digest(approved.measured_rows()?.as_bytes())),
        "Changed ABI v4 declarations, signatures or measured layout"
    );
    Ok(())
}

/// Use the exact test dependency context for both the standalone and the shared ABI probes.
pub(super) fn run() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let run = RunContext::install()?;
    let storage = tempfile::tempdir()?;
    let dir = storage.path().canonicalize()?;
    let events = {
        let mut build = CommandSpec::cargo(&root, Duration::from_secs(1800))?;
        build
            .command()
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env("CARGO_TARGET_DIR", &target)
            .args([
                "test",
                "--locked",
                "--release",
                "--no-run",
                "-p",
                "ng-gateway-sdk",
                "--test",
                "delivery_policy",
                "--message-format=json-render-diagnostics",
                "-j",
                build_jobs(),
            ]);
        let result = build.run(&run, &dir.join("sdk"), &[])?;
        result.require_success()?;
        result.log.context("No SDK compiler output")?.path
    };
    let report = verify(&root, &events, &target, &dir, &run)?;
    storage.close()?;
    println!("{report}");
    Ok(())
}

pub(super) fn verify(
    root: &Path,
    events: &Path,
    target: &Path,
    dir: &Path,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let scope = run.bounded(Duration::from_secs(240))?;
    let sdk = root.join("ng-gateway-sdk");
    let header = sdk.join("abi/ng_gateway_plugin_v4.h");
    let abi = sdk.join("src/ffi/abi.rs");
    let deps = target.join("release/deps");
    let initial = digest(events)?;
    let libraries = compiler::libraries(
        root,
        &cargo::events(events)?,
        &deps,
        "ng-gateway-sdk",
        "ng_gateway_sdk",
        false,
    )?;
    let header_sha = digest(&header)?;
    let abi_sha = digest(&abi)?;
    let target = Target::host()?;
    let approved = Contract::approved(target)?;
    let layout = Layout::parse(&fs::read_to_string(&abi)?)?;
    approved
        .check_rust(&layout)
        .with_context(|| format!("Rust ABI for {}", target.triple()))?;
    header::verify(
        &fs::read_to_string(&header)?,
        &approved,
        target,
        dir,
        &scope,
    )
    .with_context(|| format!("C ABI for {}", target.triple()))?;
    layout.write_programs(dir, &approved)?;
    let mut compile = CommandSpec::tool("cc", dir, Duration::from_secs(30))?;
    compile.inherit(&["HOME", "SDKROOT"]);
    compile
        .command()
        .args(["-std=c11", "-Wall", "-Werror", "-I"])
        .arg(sdk.join("abi"))
        .args(["layout.c", "-o", "layout-c"]);
    execute(compile, &scope, &dir.join("compile-c"))?;
    let probe = CommandSpec::new(&dir.join("layout-c"), dir, Duration::from_secs(10))?;
    let expected = execute(probe, &scope, &dir.join("observed-c"))?;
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
    for (i, library) in libraries.keys().enumerate() {
        let path = dir.join(format!("layout-rust-{i}"));
        let mut rustc = CommandSpec::tool("rustc", root, Duration::from_secs(120))?;
        rustc.inherit(&["HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "SDKROOT"]);
        rustc
            .command()
            .args([
                "--edition=2021",
                "-Dwarnings",
                "-Cpanic=abort",
                "-Clto=fat",
                "-L",
            ])
            .arg(format!("dependency={}", deps.display()))
            .arg("--extern")
            .arg(format!("ng_gateway_sdk={}", library.display()))
            .arg(dir.join("layout.rs"))
            .arg("-o")
            .arg(&path);
        execute(rustc, &scope, &dir.join(format!("compile-rust-{i}")))?;
        let probe = CommandSpec::new(&path, dir, Duration::from_secs(10))?;
        compare(
            &expected,
            &execute(probe, &scope, &dir.join(format!("observed-rust-{i}")))?,
            library,
        )?;
    }
    compiler::unchanged(&libraries)?;
    ensure!(
        initial == digest(events)? && abi_sha == digest(&abi)? && header_sha == digest(&header)?,
        "ABI source or compiler event stream changed"
    );
    let layout_sha256 = hex::encode(Sha256::digest(expected.as_bytes()));
    compare(&approved.measured_rows()?, &expected, &header)
        .with_context(|| format!("Measured ABI layout for {}", target.triple()))?;
    let mut hashes = libraries.into_values().collect::<Vec<_>>();
    hashes.sort();
    Ok(serde_json::to_value(Receipt {
        target: target.triple().to_owned(),
        reference_sha256: approved.reference_sha256(),
        structures: layout.fields.len(),
        field_offsets: layout.fields.values().map(Vec::len).sum(),
        callback_fields: layout.callbacks.len(),
        status_codes: codes.len(),
        entry_signature: approved.entry.alias.clone(),
        declarations_sha256: layout.declarations_sha256()?,
        layout_sha256,
        header_sha256: header_sha,
        rust_abi_sha256: abi_sha,
        cargo_events_sha256: initial,
        libraries_sha256: hashes,
    })?)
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
