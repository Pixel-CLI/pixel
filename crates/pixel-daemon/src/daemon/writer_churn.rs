// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Fixed, in-process slow-writer workload for the memory comparison in #1437.

use super::*;

const BATCHES: usize = 160;
const PATHS: usize = 1024;

struct SlowWriter(Arc<std::sync::atomic::AtomicUsize>);

impl Corpus for SlowWriter {
    fn root(&self) -> &Path {
        Path::new("/fixture")
    }

    fn handle(&mut self, _: Request) -> Response {
        unreachable!()
    }

    fn apply_change(&mut self, _: &Path, _: bool) {
        unreachable!()
    }

    fn apply_changes(&mut self, changes: &[(PathBuf, bool)]) {
        let batch = self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(changes.len(), PATHS);
        assert!(changes[0].0.ends_with(format!("{batch}/0.rs")));
        std::thread::sleep(Duration::from_millis(8));
    }
}

#[test]
#[ignore = "run in a separate process to measure peak RSS"]
fn sustained_writer_churn() {
    let (tx, rx) = writer_channel();
    let busy = Arc::new(Busy::default());
    let mut producer = Queued::new("/fixture".into(), tx, Arc::clone(&busy));
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut corpus = SlowWriter(Arc::clone(&started));
    let writer = std::thread::spawn(move || run_writer(&mut corpus, &rx, &busy));
    let prefix = "directory/".repeat(12);
    let mut peak = 0;
    for batch in 0..BATCHES {
        let paths: Vec<_> = (0..PATHS)
            .map(|i| {
                (
                    PathBuf::from(format!("/fixture/{prefix}{batch}/{i}.rs")),
                    false,
                )
            })
            .collect();
        producer.apply_changes(&paths);
        peak = peak.max((batch + 1).saturating_sub(started.load(Ordering::SeqCst)));
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(producer);
    writer.join().unwrap();
    assert_eq!(started.load(Ordering::SeqCst), BATCHES);
    eprintln!("peak waiting batches={peak}, paths={}", peak * PATHS);
}
