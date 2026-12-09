//! Background jobs: commands that keep running after the request that
//! started them returns, with their output kept by the front of the box's
//! node to read later.
//!
//! A job is an ordinary exec whose streams the front reads into memory
//! instead of a WebSocket. Each stream keeps its last `KEEP` bytes;
//! readers ask from an offset counted from the start of the stream, so a
//! reader that falls behind learns how much it missed. Jobs live as long as
//! the service: a restart loses their output, and the command may go on in
//! the box without anyone reading it, as `lxc-attach` does not stop it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proxbox_api::types::{JobInfo, JobOutput, JobState};
use tokio::sync::watch;

/// Output kept per stream of one job; older output is dropped first.
pub const KEEP: usize = 8 << 20;

/// Most output one read returns per stream.
pub const READ_MAX: usize = 1 << 20;

/// Longest a read waits for new output.
pub const WAIT_MAX: Duration = Duration::from_secs(30);

/// Jobs one token may hold on one node. At this many, a new job makes room
/// by forgetting the token's oldest finished job; only this many running
/// jobs refuse a new one. The cap bounds the output kept in memory.
pub const PER_OWNER: usize = 64;

/// A finished job is forgotten this long after it ended.
pub const KEEP_FINISHED: Duration = Duration::from_secs(3600);

/// The last `KEEP` bytes of one output stream, and how many came before.
#[derive(Debug, Default)]
pub struct Stream {
    kept: VecDeque<u8>,
    /// Offset of the first kept byte from the start of the stream.
    start: u64,
}

impl Stream {
    pub fn push(&mut self, data: &[u8]) {
        self.kept.extend(data);
        let over = self.kept.len().saturating_sub(KEEP);
        if over > 0 {
            self.kept.drain(..over);
            self.start += over as u64;
        }
    }

    /// Bytes from `offset` on, at most `max`. Returns where they start,
    /// which is later than `offset` when that part was dropped.
    pub fn read(&self, offset: u64, max: usize) -> (u64, Vec<u8>) {
        let from = offset.max(self.start);
        let skip = usize::try_from(from - self.start).unwrap_or(usize::MAX).min(self.kept.len());
        let bytes: Vec<u8> = self.kept.iter().skip(skip).take(max).copied().collect();
        (from, bytes)
    }

    /// Offset just past the last byte.
    pub fn end(&self) -> u64 {
        self.start + self.kept.len() as u64
    }
}

/// One job.
pub struct Job {
    pub info: Mutex<JobInfo>,
    pub stdout: Mutex<Stream>,
    pub stderr: Mutex<Stream>,
    /// Bumped on every output and state change, for readers that wait.
    pub changed: watch::Sender<u64>,
    /// The worker request running the command, to stop it.
    pub call: u64,
    /// When it ended, for forgetting it later.
    pub ended: Mutex<Option<std::time::Instant>>,
}

impl Job {
    pub fn new(info: JobInfo, call: u64) -> Arc<Self> {
        Arc::new(Self {
            info: Mutex::new(info),
            stdout: Mutex::default(),
            stderr: Mutex::default(),
            changed: watch::channel(0).0,
            call,
            ended: Mutex::new(None),
        })
    }

    pub fn info(&self) -> JobInfo {
        lock(&self.info).clone()
    }

    pub fn output(&self, tag_stdout: bool, data: &[u8]) {
        let stream = if tag_stdout { &self.stdout } else { &self.stderr };
        lock(stream).push(data);
        self.changed.send_modify(|n| *n += 1);
    }

    pub fn finish(&self, state: JobState, exit_code: Option<i32>, error: Option<String>) {
        {
            let mut info = lock(&self.info);
            info.state = state;
            info.exit_code = exit_code;
            info.error = error;
            info.ended = Some(unix_now());
        }
        *lock(&self.ended) = Some(std::time::Instant::now());
        self.changed.send_modify(|n| *n += 1);
    }

    pub fn running(&self) -> bool {
        lock(&self.info).state == JobState::Running
    }

    /// Output from the given offsets. Waits up to `wait` for something new
    /// when there is nothing past them and the job still runs.
    pub async fn read(&self, stdout_offset: u64, stderr_offset: u64, wait: Duration) -> JobOutput {
        let mut changes = self.changed.subscribe();
        let nothing_new =
            || lock(&self.stdout).end() <= stdout_offset && lock(&self.stderr).end() <= stderr_offset && self.running();
        if nothing_new() && !wait.is_zero() {
            let _ = tokio::time::timeout(wait.min(WAIT_MAX), async {
                while nothing_new() {
                    if changes.changed().await.is_err() {
                        return;
                    }
                }
            })
            .await;
        }
        let info = self.info();
        let (stdout_from, stdout, stdout_end) = {
            let s = lock(&self.stdout);
            let (from, bytes) = s.read(stdout_offset, READ_MAX);
            (from, bytes, s.end())
        };
        let (stderr_from, stderr, stderr_end) = {
            let s = lock(&self.stderr);
            let (from, bytes) = s.read(stderr_offset, READ_MAX);
            (from, bytes, s.end())
        };
        JobOutput {
            job: info,
            stdout_offset: stdout_from,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stdout_next: stdout_from + stdout.len() as u64,
            stdout_end,
            stderr_offset: stderr_from,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            stderr_next: stderr_from + stderr.len() as u64,
            stderr_end,
        }
    }
}

/// Every job of this node, by ID.
#[derive(Default)]
pub struct Jobs(Mutex<HashMap<String, Arc<Job>>>);

impl Jobs {
    pub fn get(&self, id: &str) -> Option<Arc<Job>> {
        self.forget_old();
        lock(&self.0).get(id).cloned()
    }

    /// The jobs `owner` has on box `box_id`, oldest first.
    pub fn of_box(&self, owner: &str, box_id: &str) -> Vec<JobInfo> {
        self.forget_old();
        let mut jobs: Vec<JobInfo> = lock(&self.0)
            .values()
            .map(|job| job.info())
            .filter(|info| info.owner == owner && info.box_id == box_id)
            .collect();
        jobs.sort_by_key(|info| info.started);
        jobs
    }

    /// Makes room for one more job of `owner`, forgetting its oldest
    /// finished jobs if it holds `PER_OWNER`. Checked before a command
    /// starts, so a refused command never runs.
    pub fn make_room(&self, owner: &str) -> Result<(), String> {
        self.forget_old();
        make_room(&mut lock(&self.0), owner)
    }

    /// Adds a job, after making room as `make_room` does.
    pub fn add(&self, job: Arc<Job>) -> Result<(), String> {
        self.forget_old();
        let info = job.info();
        let mut jobs = lock(&self.0);
        make_room(&mut jobs, &info.owner)?;
        jobs.insert(info.id, job);
        Ok(())
    }

    fn forget_old(&self) {
        lock(&self.0).retain(|_, job| lock(&job.ended).is_none_or(|ended| ended.elapsed() < KEEP_FINISHED));
    }
}

/// Forgets `owner`'s oldest finished jobs until it holds fewer than
/// `PER_OWNER`; fails when the rest are all running.
fn make_room(jobs: &mut HashMap<String, Arc<Job>>, owner: &str) -> Result<(), String> {
    while jobs.values().filter(|j| j.info().owner == owner).count() >= PER_OWNER {
        let oldest = jobs
            .iter()
            .filter(|(_, j)| j.info().owner == owner)
            .filter_map(|(id, j)| lock(&j.ended).map(|ended| (ended, id.clone())))
            .min();
        let Some((_, id)) = oldest else {
            return Err(format!("{owner} already has {PER_OWNER} running jobs on this node; wait for some to end"));
        };
        jobs.remove(&id);
    }
    Ok(())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}
