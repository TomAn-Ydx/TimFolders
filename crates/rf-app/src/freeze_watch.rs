//! Freeze detector: a watchdog on the app's main thread.
//!
//! Every tick of the UI — each frame drawn, and the cloud poller's 3-second loop — bumps
//! [`beat`]. If the counter stops moving for [`STALLED`] or longer the GUI is blocked, and
//! this writes a report of every thread (state, wchan, the syscall each is blocked on) to a
//! file under the data folder. The next freeze then says exactly where the main thread is
//! stuck instead of leaving us to guess:
//!
//! * main thread in state `D` on a filesystem syscall (`newfstatat`, `getdents64`, `statfs`,
//!   `openat`, …) — a mount is hanging the UI; the `wchan` names the kernel wait;
//! * `futex` — the thread waits on a lock (a deadlock or a lock held across slow I/O);
//! * `epoll_wait` / `poll` — the loop is merely waiting, which is not a freeze.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Bumped on the UI thread: once per drawn frame, and once per cloud-poller tick.
static BEAT: AtomicU64 = AtomicU64::new(0);
/// The OS tid of the thread that runs the app loop (set in `main` before the loop starts).
static MAIN_TID: AtomicU32 = AtomicU32::new(0);
/// How long without a tick before the GUI counts as frozen and a report is written.
const STALLED: Duration = Duration::from_secs(10);

/// Records a tick of the UI thread. A relaxed fetch-add; called on every frame.
pub fn beat() {
    BEAT.fetch_add(1, Ordering::Relaxed);
}

/// Remembers the calling thread's tid as the app's main thread. Call from `main` before the
/// app loop starts (the loop runs on the calling thread).
pub fn set_main_tid() {
    MAIN_TID.store(unsafe { libc::gettid() } as u32, Ordering::Relaxed);
}

/// Starts the watchdog. One report per freeze episode: once the heartbeat moves again the
/// watchdog re-arms, so a long freeze is still a single report.
pub fn start() {
    let _ = std::thread::Builder::new()
        .name("rf-freeze-watch".to_string())
        .spawn(|| {
            let mut seen = BEAT.load(Ordering::Relaxed);
            let mut alive_since = Instant::now();
            let mut alive = false; // has the UI ticked at all yet (a slow start is not a freeze)
            let mut reported = false;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let beat = BEAT.load(Ordering::Relaxed);
                if beat != seen {
                    seen = beat;
                    alive = true;
                    alive_since = Instant::now();
                    reported = false;
                    continue;
                }
                if !alive {
                    continue;
                }
                let stalled = alive_since.elapsed();
                if stalled >= STALLED && !reported {
                    reported = true;
                    write_report(stalled);
                }
            }
        });
}

/// Writes what every thread is doing to `freeze-reports/freeze-<ms>.txt` under the data
/// folder; stderr says where (a frozen GUI cannot show it).
fn write_report(stalled: Duration) {
    let now_ms = || SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let mut out = format!(
        "TimFolders: the main thread has not ticked for {:.0}s\nreport written at {ms} ms since epoch\n\n",
        stalled.as_secs_f64(),
        ms = now_ms(),
    );
    let main = MAIN_TID.load(Ordering::Relaxed);
    let mut rows: Vec<(u32, String)> = Vec::new();
    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        for t in tasks.flatten() {
            let Ok(tid) = t.file_name().to_string_lossy().parse::<u32>() else { continue };
            let comm = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
            // the state letter sits right after the comm in parentheses
            let state = std::fs::read_to_string(t.path().join("stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| rest.chars().next().unwrap_or('?')))
                .unwrap_or('?');
            let wchan = std::fs::read_to_string(t.path().join("wchan")).unwrap_or_default();
            let syscall = std::fs::read_to_string(t.path().join("syscall")).unwrap_or_default();
            let mark = if tid == main { "  <== MAIN" } else { "" };
            rows.push((
                tid,
                format!(
                    "tid {tid}{mark} state {state} comm {:?} wchan {:?}\n    syscall {}",
                    comm.trim(),
                    wchan.trim(),
                    syscall.trim()
                ),
            ));
        }
    }
    rows.sort();
    for (_, r) in rows {
        out.push_str(&r);
        out.push('\n');
    }
    // the main thread's kernel stack where the kernel allows it: the exact wait function
    if let Ok(stack) = std::fs::read_to_string(format!("/proc/self/task/{main}/stack")) {
        out.push_str("\nmain thread kernel stack:\n");
        out.push_str(&stack);
    }
    let dir = crate::settings::local_data_dir().unwrap_or_else(std::env::temp_dir).join("freeze-reports");
    let path = dir.join(format!("freeze-{ms}.txt", ms = now_ms()));
    eprintln!("freeze watch: main thread stalled for {stalled:?}; report: {}", path.display());
    if std::fs::create_dir_all(&dir).is_ok() {
        if let Err(e) = std::fs::write(&path, &out) {
            eprintln!("freeze watch: could not write report: {e}");
        }
    }
}