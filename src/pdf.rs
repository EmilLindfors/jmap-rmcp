//! A PDF's text layer, read in a child process.
//!
//! A PDF attached to an email was written by whoever sent the email. Parsing
//! one can panic, loop, or inflate a few megabytes of compressed streams into
//! gigabytes. So the parsing runs in a child, `jmap-rmcp pdf-text`, which
//! limits its own memory and CPU time before it reads anything. It starts
//! with an empty environment, so it holds none of the server's credentials,
//! and it is killed at a deadline. What goes wrong in it is a PDF that could
//! not be read, not a server that ran its host out of memory.

use std::{
    io::{Read as _, Write as _},
    path::Path,
    process::{ExitCode, Stdio},
    time::Duration,
};

use serde::{Deserialize, Serialize};

/// The largest PDF that is read.
pub const MAX_PDF: u64 = 20 << 20;
/// How long the child may take before it is killed.
const DEADLINE: Duration = Duration::from_secs(30);
/// The address space the child may use, where the system can limit it.
const MAX_MEMORY: u64 = 512 << 20;
/// The CPU time the child may use, in seconds.
const MAX_CPU_SECONDS: u64 = 20;
/// Readers at once. An agent runs a round's tool calls together, so five
/// crafted PDFs in one round would otherwise be five times [`MAX_MEMORY`].
static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
/// The most text the child returns, in bytes over all pages.
const MAX_TEXT: usize = 2 << 20;
/// Letters and digits per page, on average, below which the pages are taken
/// for pictures of pages. A scan has no text layer, or only a stamp or a
/// header in one.
const MIN_TEXT_PER_PAGE: usize = 32;

/// What the child writes to its standard output.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Pages(Vec<String>),
    Error(String),
}

/// A PDF's text, as the child read it.
#[derive(Debug)]
pub enum Text {
    /// The text of each page.
    Pages(Vec<String>),
    /// Why the PDF could not be read.
    Unreadable(String),
}

/// Reads a PDF's text layer in a child process of this program.
pub async fn read(pdf: &[u8]) -> Text {
    match std::env::current_exe() {
        Ok(exe) => read_with(&exe, &["pdf-text"], pdf, DEADLINE).await,
        Err(e) => Text::Unreadable(format!("this program's path is unknown: {e}")),
    }
}

async fn read_with(program: &Path, args: &[&str], pdf: &[u8], deadline: Duration) -> Text {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Ok(_reading) = READERS.acquire().await else {
        return Text::Unreadable("the PDF reader is shut".into());
    };
    let mut child = match tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return Text::Unreadable(format!("the PDF reader did not start: {e}")),
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Text::Unreadable("the PDF reader has no pipes".into());
    };
    // JSON escaping at most doubles the text, near enough; one byte more
    // says the child wrote more than it may.
    let limit = 2 * MAX_TEXT as u64 + 1024;
    let work = async {
        // A child that stops reading early has failed, and says so on its
        // standard output; the broken pipe adds nothing.
        let write = async move {
            let _ = stdin.write_all(pdf).await;
        };
        let mut out = Vec::new();
        let mut stdout = stdout.take(limit + 1);
        let read = stdout.read_to_end(&mut out);
        let ((), read) = tokio::join!(write, read);
        read?;
        if out.len() as u64 > limit {
            return Ok(None);
        }
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(Some((status, out)))
    };
    let outcome = tokio::time::timeout(deadline, work).await;
    let (status, out) = match outcome {
        Ok(Ok(Some(done))) => done,
        Ok(Ok(None)) => {
            let _ = child.kill().await;
            return Text::Unreadable("the PDF reader wrote more than it may".into());
        }
        Ok(Err(e)) => {
            let _ = child.kill().await;
            return Text::Unreadable(format!("the PDF reader could not be heard: {e}"));
        }
        Err(_) => {
            let _ = child.kill().await;
            return Text::Unreadable(format!(
                "reading it took longer than {} s",
                deadline.as_secs()
            ));
        }
    };
    match serde_json::from_slice::<Answer>(&out) {
        Ok(Answer::Pages(pages)) => Text::Pages(pages),
        Ok(Answer::Error(why)) => Text::Unreadable(why),
        Err(_) => Text::Unreadable(match status.code() {
            Some(code) => format!("the PDF reader failed on it (exit status {code})"),
            None => {
                "the PDF reader was stopped by a signal, most likely at its memory or CPU limit"
                    .into()
            }
        }),
    }
}

/// `jmap-rmcp pdf-text`: reads a PDF on standard input and writes its pages'
/// text to standard output as JSON. [`read`] runs it.
pub fn child(max_memory: Option<u64>) -> ExitCode {
    let answer = match limit_self(max_memory.unwrap_or(MAX_MEMORY)) {
        Err(e) => Answer::Error(format!("the PDF reader could not limit itself: {e}")),
        Ok(()) => {
            let mut pdf = Vec::new();
            match std::io::stdin().take(MAX_PDF + 1).read_to_end(&mut pdf) {
                Err(e) => Answer::Error(format!("the PDF could not be received: {e}")),
                Ok(_) if pdf.len() as u64 > MAX_PDF => {
                    Answer::Error(format!("the PDF is over {} MB", MAX_PDF >> 20))
                }
                Ok(_) => match pages_of(&pdf) {
                    Ok(pages) => Answer::Pages(pages),
                    Err(why) => Answer::Error(why),
                },
            }
        }
    };
    let read = matches!(answer, Answer::Pages(_));
    let mut stdout = std::io::stdout().lock();
    if serde_json::to_writer(&mut stdout, &answer).is_err() || stdout.flush().is_err() {
        return ExitCode::FAILURE;
    }
    if read {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Limits the address space where the system can, and the CPU time.
#[cfg(unix)]
fn limit_self(max_memory: u64) -> std::io::Result<()> {
    use rustix::process::{Resource, Rlimit, setrlimit};
    let cap = |n| Rlimit {
        current: Some(n),
        maximum: Some(n),
    };
    // macOS does not enforce an address-space limit; the deadline and the
    // CPU limit still hold there.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    setrlimit(Resource::As, cap(max_memory))?;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = max_memory;
    setrlimit(Resource::Cpu, cap(MAX_CPU_SECONDS))?;
    Ok(())
}

#[cfg(not(unix))]
fn limit_self(_max_memory: u64) -> std::io::Result<()> {
    Ok(())
}

/// The text of each page, cut to [`MAX_TEXT`] bytes in all.
fn pages_of(pdf: &[u8]) -> Result<Vec<String>, String> {
    let mut pages = pdf_extract::extract_text_from_mem_by_pages(pdf).map_err(|e| e.to_string())?;
    cut_to(&mut pages, MAX_TEXT);
    Ok(pages)
}

/// Cuts the pages to `max` bytes in all, each on a character boundary.
fn cut_to(pages: &mut [String], max: usize) {
    let mut room = max;
    for page in pages {
        if page.len() > room {
            let mut cut = room;
            while !page.is_char_boundary(cut) {
                cut -= 1;
            }
            page.truncate(cut);
        }
        room -= page.len();
    }
}

/// Whether the pages carry text, rather than being pictures of pages.
pub fn has_text_layer(pages: &[String]) -> bool {
    let letters = pages
        .iter()
        .flat_map(|page| page.chars())
        .filter(|c| c.is_alphanumeric())
        .count();
    !pages.is_empty() && letters >= MIN_TEXT_PER_PAGE * pages.len()
}

/// The pages as one text: lines trimmed at their end, runs of blank lines
/// kept to one, and each page headed by its number when there are several.
pub fn text(pages: &[String]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        if pages.len() > 1 {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.push(format!("[page {}]", i + 1));
        }
        for line in page.lines().map(str::trim_end) {
            if line.is_empty() && lines.last().is_none_or(|last| last.is_empty()) {
                continue;
            }
            lines.push(line.to_string());
        }
        while lines.last().is_some_and(|last| last.is_empty()) {
            lines.pop();
        }
    }
    lines.join("\n")
}

/// PDFs built for tests, shared with the integration tests.
#[cfg(test)]
#[path = "../tests/support/pdfs.rs"]
pub(crate) mod test_pdfs;

#[cfg(test)]
mod tests {
    use super::test_pdfs::{scan_pdf, text_pdf};
    use super::*;

    const INVOICE: &str = "Invoice 4711 from Example AS. Amount due NOK 1234.50 by 2027-01-31, KID 0012345678903, account 1234.56.78903.";

    #[test]
    fn a_text_layer_is_read_page_by_page() {
        let pages = pages_of(&text_pdf(&[
            INVOICE,
            "Page two says thank you for your order.",
        ]))
        .unwrap();
        assert_eq!(pages.len(), 2);
        assert!(pages[0].contains("KID 0012345678903"), "{pages:?}");
        assert!(pages[1].contains("thank you"), "{pages:?}");
        assert!(has_text_layer(&pages));
        let text = text(&pages);
        assert!(text.starts_with("[page 1]\n"), "{text}");
        assert!(text.contains("\n\n[page 2]\n"), "{text}");
        assert!(!text.contains("\n\n\n"), "{text:?}");
    }

    #[test]
    fn a_scan_has_no_text_layer() {
        let pages = pages_of(&scan_pdf()).unwrap();
        assert_eq!(pages.len(), 1);
        assert!(!has_text_layer(&pages), "{pages:?}");
    }

    #[test]
    fn a_stamp_on_a_scan_is_not_a_text_layer() {
        assert!(!has_text_layer(&["Scanned 2027-01-14".to_string()]));
        assert!(!has_text_layer(&[]));
    }

    #[test]
    fn damaged_bytes_are_an_error_not_a_panic() {
        assert!(pages_of(b"%PDF-1.5\nnot really a pdf").is_err());
    }

    #[test]
    fn text_is_cut_to_the_limit_on_a_char_boundary() {
        // "ø" is two bytes, so a limit of 5 falls inside the third, and the
        // byte left over goes to the next page.
        let mut pages = vec!["øøø".to_string(), "more".to_string()];
        cut_to(&mut pages, 5);
        assert_eq!(pages, ["øø", "m"]);
        let mut pages = vec!["ab".to_string(), "cd".to_string()];
        cut_to(&mut pages, 3);
        assert_eq!(pages, ["ab", "c"]);
    }

    #[cfg(unix)]
    mod child_process {
        use super::*;
        use std::time::Instant;

        async fn run(script: &str, deadline: Duration) -> Text {
            read_with(Path::new("/bin/sh"), &["-c", script], b"%PDF", deadline).await
        }

        #[tokio::test]
        async fn its_answer_is_read() {
            match run(r#"cat >/dev/null; printf '{"pages":["hello"]}'"#, DEADLINE).await {
                Text::Pages(pages) => assert_eq!(pages, ["hello"]),
                other => panic!("{other:?}"),
            }
        }

        #[tokio::test]
        async fn its_error_is_passed_on() {
            match run(
                r#"printf '{"error":"PDF error: no root"}'; exit 1"#,
                DEADLINE,
            )
            .await
            {
                Text::Unreadable(why) => assert_eq!(why, "PDF error: no root"),
                other => panic!("{other:?}"),
            }
        }

        #[tokio::test]
        async fn a_child_killed_by_a_signal_is_named() {
            match run("kill -9 $$", DEADLINE).await {
                Text::Unreadable(why) => assert!(why.contains("signal"), "{why}"),
                other => panic!("{other:?}"),
            }
        }

        #[tokio::test]
        async fn a_child_past_its_deadline_is_killed() {
            let started = Instant::now();
            match run("sleep 30", Duration::from_millis(200)).await {
                Text::Unreadable(why) => assert!(why.contains("longer than"), "{why}"),
                other => panic!("{other:?}"),
            }
            assert!(started.elapsed() < Duration::from_secs(5));
        }

        #[tokio::test]
        async fn a_child_that_writes_too_much_is_stopped() {
            match run("cat >/dev/null; yes", DEADLINE).await {
                Text::Unreadable(why) => assert!(why.contains("more than"), "{why}"),
                other => panic!("{other:?}"),
            }
        }

        /// Three PDFs at once are read two at a time.
        #[tokio::test]
        async fn readers_wait_their_turn() {
            let script = r#"cat >/dev/null; sleep 0.3; printf '{"pages":[]}'"#;
            let started = Instant::now();
            let (a, b, c) = tokio::join!(
                run(script, DEADLINE),
                run(script, DEADLINE),
                run(script, DEADLINE)
            );
            for text in [a, b, c] {
                assert!(matches!(text, Text::Pages(_)), "{text:?}");
            }
            assert!(
                started.elapsed() >= Duration::from_millis(550),
                "{:?}",
                started.elapsed()
            );
        }

        /// The server's environment holds its credentials. `HOME` stands in
        /// for them: it is set wherever these tests run.
        #[tokio::test]
        async fn the_child_gets_no_environment() {
            assert!(std::env::var_os("HOME").is_some());
            match run(r#"printf '{"pages":["%s"]}' "${HOME:-none}""#, DEADLINE).await {
                Text::Pages(pages) => assert_eq!(pages, ["none"]),
                other => panic!("{other:?}"),
            }
        }
    }
}
