//! **One budget of browsers for every yew-e2e run on the machine.**
//!
//! `--parallel` caps one run, but runs from several worktrees or projects stack,
//! and enough browsers at once exhaust memory until the kernel starts killing
//! them. So a run also takes a slot from a budget every run of this user
//! shares before it opens a browser, and gives it back when that browser has
//! closed.
//!
//! The budget is a counting semaphore made of lock files: `browser-<n>.lock`
//! for each `n` below its size, in [`directory`]. A slot is one of them held
//! with an exclusive `flock`, which the OS releases when the file is closed or
//! the process holding it dies, however it dies, so a killed run never leaves a
//! slot taken.
//!
//! **Every run must agree on the size for it to mean anything.** Runs that
//! disagree still share the files they both count: a run with a budget of 2
//! takes only `browser-0` and `browser-1`, so the slots a larger budget has
//! beyond those are files the smaller one never takes. Set `E2E_MAX_BROWSERS`
//! once for the whole machine where that matters; the default is computed per
//! run from the memory available when it starts.

use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::Engine;

/// How often a waiting browser asks again for a slot. Tests take seconds, so
/// this is well below anything a run would notice.
const POLL: Duration = Duration::from_millis(200);

/// How often a waiting browser says it is still waiting.
const ANNOUNCE: Duration = Duration::from_secs(30);

/// The budget where the memory available cannot be read: off Linux, or with
/// no `/proc/meminfo`. Two runs at the default `--parallel` of 2.
pub(crate) const FALLBACK: usize = 4;

/// What one browser is budgeted at, in bytes, measured as proportional set
/// size over a typical suite and rounded up: about a gigabyte for Firefox, half
/// that for Chrome.
pub(crate) fn estimate(engine: Engine) -> u64 {
    const MIB: u64 = 1024 * 1024;

    match engine {
        Engine::Firefox => 1024 * MIB,
        Engine::Chrome => 512 * MIB,
    }
}

/// A budget every run shares: `size` slots in `directory`, waited for at
/// most `wait` (`None` for ever).
#[derive(Debug, Clone)]
pub(crate) struct Budget {
    pub(crate) directory: PathBuf,
    pub(crate) size: usize,
    pub(crate) wait: Option<Duration>,
}

/// One slot of the budget, held until it drops.
#[derive(Debug)]
pub(crate) struct Slot {
    _file: File,
}

/// A wait for a slot that ran out of time. A worker meeting it stops rather
/// than failing every test left in the queue in turn.
#[derive(Debug)]
pub(crate) struct Exhausted;

impl std::fmt::Display for Exhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no browser slot came free in time")
    }
}

impl std::error::Error for Exhausted {}

/// What `--max-browsers` and `E2E_MAX_BROWSERS` between them say, else the
/// default for `engine`; `None` is no limit, which either asks for with 0.
pub(crate) fn size(flag: Option<u16>, env: Option<&str>, engine: Engine) -> Result<Option<usize>> {
    let asked = match (flag, env) {
        (Some(flag), _) => Some(usize::from(flag)),
        (None, Some(value)) => Some(value.trim().parse::<usize>().with_context(|| {
            format!("E2E_MAX_BROWSERS is {value:?}, which is not a number of browsers")
        })?),
        (None, None) => None,
    };

    Ok(match asked {
        Some(0) => None,
        Some(size) => Some(size),
        None => Some(default_size(available(), engine)),
    })
}

/// How many browsers of `engine` fit in `available` bytes, at least one, or
/// [`FALLBACK`] where that is not known.
fn default_size(available: Option<u64>, engine: Engine) -> usize {
    match available {
        Some(bytes) => usize::try_from(bytes / estimate(engine))
            .unwrap_or(usize::MAX)
            .max(1),
        None => FALLBACK,
    }
}

/// `MemAvailable` from `/proc/meminfo`, in bytes.
fn available() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    mem_available(&meminfo)
}

fn mem_available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib = line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
    kib.checked_mul(1024)
}

/// Where the budget's slots live: `$XDG_RUNTIME_DIR/yew-e2e`, which is per
/// user and cleared at logout, else a per-user directory under the system's
/// temporary directory.
pub(crate) fn directory() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(runtime).join("yew-e2e");
    }

    std::env::temp_dir().join(format!("yew-e2e-{}", user()))
}

#[cfg(unix)]
fn user() -> String {
    // SAFETY: getuid takes nothing, cannot fail and touches no memory of ours.
    let uid = unsafe { libc::getuid() };
    uid.to_string()
}

#[cfg(not(unix))]
fn user() -> String {
    std::env::var("USERNAME").unwrap_or_else(|_| String::from("user"))
}

impl Budget {
    /// Take a free slot, waiting for one at most [`Budget::wait`] and saying
    /// what it waits for while it does. Giving up is an error carrying
    /// [`Exhausted`].
    pub(crate) async fn acquire(&self) -> Result<Slot> {
        make_directory(&self.directory)?;

        if let Some(slot) = self.try_acquire()? {
            return Ok(slot);
        }

        eprintln!(
            "waiting for a browser slot: all {} in {} are held by yew-e2e runs \
             on this machine (--max-browsers, E2E_MAX_BROWSERS)",
            self.size,
            self.directory.display()
        );

        let started = tokio::time::Instant::now();
        let mut announced = started;

        loop {
            tokio::time::sleep(POLL).await;

            if let Some(slot) = self.try_acquire()? {
                eprintln!("got a browser slot after {}s", started.elapsed().as_secs());
                return Ok(slot);
            }

            let waited = started.elapsed();

            if let Some(cap) = self.wait
                && waited >= cap
            {
                return Err(anyhow::Error::new(Exhausted).context(format!(
                    "gave up waiting for a browser slot after {}s: all {} in {} \
                     are held by yew-e2e runs on this machine. Let them finish, \
                     raise --max-browsers or E2E_MAX_BROWSERS (0 is no limit) if \
                     the machine has the memory for more, or wait longer with \
                     --max-browsers-wait (0 waits for ever)",
                    waited.as_secs(),
                    self.size,
                    self.directory.display()
                )));
            }

            if announced.elapsed() >= ANNOUNCE {
                announced = tokio::time::Instant::now();
                eprintln!(
                    "still waiting for a browser slot ({}s, {} in {})",
                    waited.as_secs(),
                    self.size,
                    self.directory.display()
                );
            }
        }
    }

    /// The first free slot, or `None` when every one is held.
    fn try_acquire(&self) -> Result<Option<Slot>> {
        for n in 0..self.size {
            let path = self.directory.join(format!("browser-{n}.lock"));
            // Never unlinked, for the same reason as the run lock: a waiter
            // may already hold this inode open.
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .with_context(|| format!("opening the browser slot {}", path.display()))?;

            match file.try_lock() {
                Ok(()) => return Ok(Some(Slot { _file: file })),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => {
                    return Err(error)
                        .with_context(|| format!("locking the browser slot {}", path.display()));
                }
            }
        }

        Ok(None)
    }
}

/// The slot directory, made private to this user where it is new: under the
/// temporary directory it sits beside everybody else's.
fn make_directory(directory: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }

    builder.create(directory).with_context(|| {
        format!(
            "creating {} for the machine's browser budget",
            directory.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(directory: &Path, size: usize, wait: Option<Duration>) -> Budget {
        Budget {
            directory: directory.to_owned(),
            size,
            wait,
        }
    }

    /// **Two slots hold two browsers and a third waits**, until it gives up
    /// saying what it waited for; a slot given back is taken again.
    #[tokio::test]
    async fn a_full_budget_waits_gives_up_and_hands_back_a_released_slot() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("slots");
        let cap = Duration::from_millis(300);

        let first = budget(&directory, 2, None).acquire().await.unwrap();
        let _second = budget(&directory, 2, None).acquire().await.unwrap();

        let started = std::time::Instant::now();
        let error = budget(&directory, 2, Some(cap))
            .acquire()
            .await
            .unwrap_err();
        let waited = started.elapsed();

        assert!(waited >= cap, "gave up early, after {waited:?}");
        assert!(
            waited < Duration::from_secs(10),
            "never gave up: {waited:?}"
        );
        assert!(error.downcast_ref::<Exhausted>().is_some(), "{error:?}");
        let said = format!("{error:#}");
        assert!(said.contains("all 2 in"), "{said}");
        assert!(said.contains(&directory.display().to_string()), "{said}");

        drop(first);
        budget(&directory, 2, Some(cap)).acquire().await.unwrap();
    }

    /// **A waiter takes the slot as soon as it is given back**, within its cap.
    #[tokio::test]
    async fn a_waiter_gets_the_slot_released_while_it_waits() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("slots");

        let held = budget(&directory, 1, None).acquire().await.unwrap();
        let release = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(held);
        };
        let waiter = budget(&directory, 1, Some(Duration::from_secs(10)));
        let waiting = waiter.acquire();
        let ((), slot) = tokio::join!(release, waiting);
        slot.unwrap();
    }

    /// **Runs that disagree on the size share the slots they both count**: a
    /// run with a budget of 1 never takes `browser-1`.
    #[tokio::test]
    async fn a_smaller_budget_only_counts_its_own_slots() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("slots");
        let cap = Some(Duration::from_millis(200));

        let _large = budget(&directory, 2, None).acquire().await.unwrap();
        // The larger run's second slot is free, but not one the smaller counts.
        assert!(budget(&directory, 1, cap).acquire().await.is_err());
        budget(&directory, 2, cap).acquire().await.unwrap();
    }

    #[test]
    fn the_size_is_asked_for_or_derived_from_memory() {
        let engine = Engine::Firefox;
        assert_eq!(size(Some(3), Some("7"), engine).unwrap(), Some(3));
        assert_eq!(size(None, Some("7"), engine).unwrap(), Some(7));
        assert_eq!(size(Some(0), None, engine).unwrap(), None);
        assert_eq!(size(None, Some("0"), engine).unwrap(), None);
        assert!(size(None, Some("many"), engine).is_err());
        assert!(size(None, None, engine).unwrap().unwrap() >= 1);

        let gib = 1024 * 1024 * 1024;
        assert_eq!(default_size(Some(8 * gib), Engine::Firefox), 8);
        assert_eq!(default_size(Some(8 * gib), Engine::Chrome), 16);
        assert_eq!(default_size(Some(gib / 4), Engine::Firefox), 1);
        assert_eq!(default_size(None, Engine::Chrome), FALLBACK);
    }

    #[test]
    fn mem_available_is_read_from_meminfo() {
        let meminfo = "MemTotal:       32000000 kB\nMemFree:         1000 kB\n\
                       MemAvailable:    2048 kB\nBuffers: 1 kB\n";
        assert_eq!(mem_available(meminfo), Some(2048 * 1024));
        assert_eq!(mem_available("MemTotal: 1 kB\n"), None);
    }
}
