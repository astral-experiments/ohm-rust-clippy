use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    // Only the Ohm compiler has the compact string table expression.
    println!("cargo:rustc-check-cfg=cfg(ohm_string_table)");
    println!("cargo:rerun-if-env-changed=RUSTC");
    println!("cargo:rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
    let source = out_dir.join("string_table_probe.rs");
    std::fs::write(
        &source,
        "#![feature(rustc_private)]\nextern crate rustc_ast;\nuse rustc_ast::ast::ExprKind;\n\
         pub fn probe(expr: &ExprKind) -> bool { matches!(expr, ExprKind::StringTable { .. }) }\n",
    )
    .unwrap();
    // Bootstrap selects compiler libraries through the target and its rustflags.
    let result = Command::new(env::var_os("RUSTC").unwrap())
        .args(
            env::var("CARGO_ENCODED_RUSTFLAGS")
                .unwrap_or_default()
                .split('\u{1f}')
                .filter(|s| !s.is_empty()),
        )
        .arg("--target")
        .arg(env::var_os("TARGET").unwrap())
        .args(["--crate-type=lib", "--emit=metadata", "--out-dir"])
        .arg(&out_dir)
        .arg(source)
        .output()
        .unwrap();
    if result.status.success() {
        println!("cargo:rustc-cfg=ohm_string_table");
    }
}
