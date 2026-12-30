//! Workers with a thread each, in a process where nothing else goes on: the open files of the process are counted.
#![cfg(target_os = "linux")]

use sai3_bench::job_gate::JobGate;
use std::sync::Arc;
use std::time::Duration;

const WORKERS: usize = 200;

/// A worker takes no open files of its own: many processes may have only 1024.
#[tokio::test]
async fn many_workers_with_their_own_threads_take_no_open_files() {
    let files = || std::fs::read_dir("/proc/self/fd").unwrap().count();
    let gate = Arc::new(JobGate::default());
    let before = files();
    let go = Arc::new(tokio::sync::Semaphore::new(0));
    let running = Arc::new(tokio::sync::Semaphore::new(0));
    let tasks: Vec<_> = (0..WORKERS)
        .map(|_| {
            let (go, running) = (Arc::clone(&go), Arc::clone(&running));
            gate.spawn_on_own_thread(async move {
                // A blocking call and a timer, as in real work.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(1)).await;
                running.add_permits(1);
                drop(go.acquire().await.unwrap());
            })
        })
        .collect();
    let _all = running.acquire_many(WORKERS as u32).await.unwrap();
    assert!(
        files() < before + 10,
        "{before} open files, then {}",
        files()
    );
    go.add_permits(1);
    for task in tasks {
        task.await.unwrap();
    }
}
