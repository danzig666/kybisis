//! The interface for C, used by a program in C.

mod common;

use std::path::PathBuf;
use std::process::Command;

use common::{Server, free_port};

/// The computer this runs on, as the compiler calls it.
fn host() -> String {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let about = Command::new(rustc).arg("-vV").output().unwrap().stdout;
    let about = String::from_utf8(about).unwrap();
    let host = about.lines().find_map(|l| l.strip_prefix("host: "));
    host.unwrap().to_owned()
}

/// Builds the library as an app would get it, and tells in which folder it is.
fn library() -> PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let built = Command::new(cargo)
        .args([
            "build",
            "--locked",
            "-p",
            "kybisis-ffi",
            "--message-format=json",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    let errors = String::from_utf8_lossy(&built.stderr);
    assert!(built.status.success(), "{errors}");
    let ending = std::env::consts::DLL_SUFFIX;
    let messages = String::from_utf8(built.stdout).unwrap();
    let file = messages.lines().find_map(|line| {
        let message: serde_json::Value = serde_json::from_str(line).ok()?;
        let ours = message["target"]["name"] == "kybisis_ffi";
        let mut files = message["filenames"].as_array().filter(|_| ours)?.iter();
        let file = files.find_map(|f| f.as_str().filter(|f| f.ends_with(ending)));
        file.map(PathBuf::from)
    });
    file.expect("the library").parent().unwrap().to_owned()
}

#[test]
fn a_program_in_c_connects_two_devices() {
    let port = free_port();
    let origin = format!("http://127.0.0.1:{port}");
    let server = Server::with(port, origin, "create = \"open\"");
    let libraries = library();
    let ffi = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ffi");
    let program = server.path(if cfg!(windows) { "app.exe" } else { "app" });
    let target = host();
    let compiler = cc::Build::new()
        .target(&target)
        .host(&target)
        .opt_level(1)
        .cargo_metadata(false)
        .get_compiler();
    let mut compile = compiler.to_command();
    compile
        .current_dir(server.path(""))
        .arg(ffi.join("tests/app.c"));
    if compiler.is_like_msvc() {
        compile
            .args(["/W4", "/WX", "/D_CRT_SECURE_NO_WARNINGS", "/I"])
            .arg(ffi.join("include"))
            .arg(format!("/Fe{}", program.display()))
            .arg("/link")
            .arg(libraries.join("kybisis_ffi.dll.lib"));
    } else {
        compile
            .args([
                "-std=c99",
                "-pthread",
                "-Wall",
                "-Wextra",
                "-Wpedantic",
                "-Werror",
                "-I",
            ])
            .arg(ffi.join("include"))
            .arg("-o")
            .arg(&program)
            .arg("-L")
            .arg(&libraries)
            .arg("-lkybisis_ffi")
            .arg(format!("-Wl,-rpath,{}", libraries.display()));
        if cfg!(target_os = "linux") {
            // Finds wrong uses of memory on both sides, and what is never freed.
            compile.arg("-fsanitize=address,undefined");
        }
    }
    let compiled = compile.output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    assert!(
        compiled.status.success(),
        "{}{}",
        text(&compiled.stdout),
        text(&compiled.stderr)
    );
    let mut run = Command::new(&program);
    if cfg!(windows) {
        let path = std::env::var("PATH").unwrap();
        run.env("PATH", format!("{};{path}", libraries.display()));
    }
    let ran = run
        .args([&server.origin, server.path("").to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        ran.status.success() && text(&ran.stdout).trim() == "fine",
        "{}: {}{}",
        ran.status,
        text(&ran.stdout),
        text(&ran.stderr)
    );
}
