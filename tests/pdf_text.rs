//! The PDF reader as the server runs it: `jmap-rmcp pdf-text` with a PDF on
//! standard input, and its pages' text as JSON on standard output.

mod support {
    pub mod pdfs;
}

use std::{
    io::{Read as _, Write as _},
    process::{Command, ExitStatus, Stdio},
};

use serde_json::Value;
use support::pdfs::{inflating_pdf, text_pdf};

/// Runs the reader on `pdf`, as the server does: with no environment.
fn read(pdf: &[u8], args: &[&str]) -> (ExitStatus, Option<Value>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_jmap-rmcp"))
        .arg("pdf-text")
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the reader starts");
    let mut stdin = child.stdin.take().unwrap();
    let pdf = pdf.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&pdf);
    });
    let mut out = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    writer.join().unwrap();
    let status = child.wait().unwrap();
    (status, serde_json::from_slice(&out).ok())
}

#[test]
fn a_pdf_with_text_is_read() {
    let pdf = text_pdf(&["Amount due NOK 1234.50, KID 0012345678903."]);
    let (status, answer) = read(&pdf, &[]);
    assert!(status.success(), "{status:?} {answer:?}");
    let page = answer.unwrap()["pages"][0].as_str().unwrap().to_string();
    assert!(page.contains("KID 0012345678903"), "{page}");
}

#[test]
fn a_damaged_pdf_is_answered_with_an_error() {
    let (status, answer) = read(b"%PDF-1.5\nnot really a pdf", &[]);
    assert!(!status.success());
    assert!(answer.unwrap()["error"].is_string());
}

/// A crafted PDF can inflate a megabyte into a gigabyte. The reader stops at
/// its own memory limit, here lowered to 256 MiB, and only the reader stops.
/// A failed allocation aborts it; its CPU limit would end it with SIGXCPU.
#[cfg(target_os = "linux")]
#[test]
fn a_pdf_that_inflates_past_the_memory_limit_stops_the_reader() {
    use std::os::unix::process::ExitStatusExt as _;
    const SIGABRT: i32 = 6;
    let pdf = inflating_pdf(1 << 30);
    assert!(pdf.len() < 4 << 20, "{} bytes", pdf.len());
    let (status, answer) = read(&pdf, &["--max-memory", &(256u64 << 20).to_string()]);
    assert_eq!(status.signal(), Some(SIGABRT), "{status:?} {answer:?}");
}
