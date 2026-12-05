//! Micro benchmark for the HTML path rewriter.
//!
//! Builds the same ~1 MB document as the Node benchmark:
//!
//! ```text
//! "<html><body>" + "<a href=\"/x\">x</a><img src=\"/i.png\">".repeat(20000) + "</body></html>"
//! ```
//!
//! rewrites it 200 times per round and prints ms/document and MB/s. Five
//! rounds are reported with the best (least contended) result, because CI /
//! laptop timings are noisy.
//!
//! Run with:
//!
//! ```text
//! cargo run --release -p railgate-rewrite --example bench_rewrite
//! ```

use std::hint::black_box;
use std::time::Instant;

use railgate_rewrite::{rewrite_html, HtmlPathRewriter};

const PREFIX: &str = "/_t/abc123";
const REPEATS: usize = 20_000;
const ITERATIONS: usize = 200;
const ROUNDS: usize = 5;

fn main() {
    let mut doc = String::from("<html><body>");
    for _ in 0..REPEATS {
        doc.push_str("<a href=\"/x\">x</a><img src=\"/i.png\">");
    }
    doc.push_str("</body></html>");
    let input = doc.as_bytes();

    // Correctness: every one of the two URLs per repeat gets exactly one
    // prefix inserted.
    let sample = rewrite_html(input, PREFIX);
    assert_eq!(sample.len(), input.len() + REPEATS * 2 * PREFIX.len());
    let expected_href = format!("href=\"{PREFIX}/x\"");
    assert!(sample
        .windows(expected_href.len())
        .any(|w| w == expected_href.as_bytes()));

    println!(
        "document: {} bytes ({:.2} MiB), {ITERATIONS} iterations/round, {ROUNDS} rounds",
        input.len(),
        input.len() as f64 / (1024.0 * 1024.0)
    );

    // ── rewrite_html (allocates the output buffer) ──
    let mut best = f64::MAX;
    for _ in 0..ROUNDS {
        for _ in 0..5 {
            black_box(rewrite_html(black_box(input), PREFIX));
        }
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            black_box(rewrite_html(black_box(input), PREFIX));
        }
        let per_doc = start.elapsed().as_secs_f64() / ITERATIONS as f64;
        best = best.min(per_doc);
        println!("  rewrite_html round: {:.3} ms/doc", per_doc * 1000.0);
    }
    report("rewrite_html best", input.len(), best);

    // ── optional lol_html backend, for comparison ──
    #[cfg(feature = "lol-html-backend")]
    {
        let mut best = f64::MAX;
        for _ in 0..ROUNDS.min(3) {
            for _ in 0..2 {
                black_box(railgate_rewrite::lol_html_backend::rewrite_html(
                    black_box(input),
                    PREFIX,
                ));
            }
            let start = Instant::now();
            for _ in 0..ITERATIONS {
                black_box(railgate_rewrite::lol_html_backend::rewrite_html(
                    black_box(input),
                    PREFIX,
                ));
            }
            best = best.min(start.elapsed().as_secs_f64() / ITERATIONS as f64);
        }
        report("lol_html backend best", input.len(), best);
    }

    // ── streaming, sink discards output (rewriting CPU only) ──
    let mut sink_bytes = 0usize;
    let mut best = f64::MAX;
    for _ in 0..ROUNDS {
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            let mut rw = HtmlPathRewriter::new(PREFIX, |c: &[u8]| sink_bytes += c.len());
            rw.write(black_box(input)).unwrap();
            rw.end().unwrap();
        }
        let per_doc = start.elapsed().as_secs_f64() / ITERATIONS as f64;
        best = best.min(per_doc);
    }
    black_box(sink_bytes);
    report("streaming best", input.len(), best);

    // ── streaming in 64 KiB chunks ──
    let mut sink_bytes = 0usize;
    let mut best = f64::MAX;
    for _ in 0..ROUNDS {
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            let mut rw = HtmlPathRewriter::new(PREFIX, |c: &[u8]| sink_bytes += c.len());
            for chunk in input.chunks(64 * 1024) {
                rw.write(chunk).unwrap();
            }
            rw.end().unwrap();
        }
        let per_doc = start.elapsed().as_secs_f64() / ITERATIONS as f64;
        best = best.min(per_doc);
    }
    black_box(sink_bytes);
    report("stream 64KiB best", input.len(), best);
}

fn report(label: &str, bytes: usize, per_doc_secs: f64) {
    let mb = bytes as f64 / 1e6;
    println!(
        "{label}: {:.3} ms/doc, {:.1} MB/s (1 MB = 1e6 B), {:.1} MiB/s",
        per_doc_secs * 1000.0,
        mb / per_doc_secs,
        (bytes as f64 / (1024.0 * 1024.0)) / per_doc_secs
    );
}
