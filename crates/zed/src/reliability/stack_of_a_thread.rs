use std::ffi::{c_int, c_void};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};

const MOST_FRAMES: usize = 256;
const LONGEST_NAME: usize = 300;

static FRAMES: [AtomicUsize; MOST_FRAMES] = [const { AtomicUsize::new(0) }; MOST_FRAMES];

/// One more than the number of the frames, or zero as long as they are not taken down.
static TAKEN: AtomicUsize = AtomicUsize::new(0);

/// The functions that a thread of this process is in, the innermost first. A signal
/// interrupts the thread for that, and it goes on afterwards.
pub(super) fn stack_of(thread: libc::pid_t) -> Result<String> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);

    // SAFETY: a walk that ends at once touches nothing but this stack.
    // The first walk of a process prepares tables, which a signal is no place for.
    unsafe { backtrace::trace_unsynchronized(|_| false) };
    let signal = libc::SIGRTMIN() + 10;
    listen_to(signal)?;
    TAKEN.store(0, Ordering::Release);
    // SAFETY: the call takes numbers only, and `listen_to` has set what the signal does.
    let sent = unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), thread, signal) };
    ensure!(
        sent == 0,
        "no signal for the thread: {}",
        std::io::Error::last_os_error()
    );
    for _ in 0..100 {
        if let Some(number) = TAKEN.load(Ordering::Acquire).checked_sub(1) {
            return Ok(names_of(FRAMES.get(..number).unwrap_or(&FRAMES)));
        }
        thread::sleep(Duration::from_millis(10));
    }
    bail!("the thread does not react to a signal")
}

/// Whether a thread of this process works or waits, as the kernel sees it.
pub(super) fn state_of(thread: libc::pid_t) -> Result<&'static str> {
    let known = std::fs::read_to_string(format!("/proc/self/task/{thread}/stat"))?;
    // The name of the thread stands before it in brackets, and may hold brackets of its own.
    let (_, behind_the_name) = known.rsplit_once(") ").context("a state without a name")?;
    Ok(match behind_the_name.chars().next() {
        Some('R') => "it works",
        Some('S') => "it waits",
        Some('D') => "it waits for a disk or a driver",
        Some('T' | 't') => "it is stopped",
        _ => "it is in a state without a name",
    })
}

fn listen_to(signal: c_int) -> Result<()> {
    let ours = take_down_the_stack as *const () as libc::sighandler_t;
    // SAFETY: zeroes are a valid `sigaction`, and both pointers are to live values. The
    // handler stays for good: without one the signal would end the process.
    let result = unsafe {
        let mut before: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut before);
        ensure!(
            before.sa_sigaction == libc::SIG_DFL || before.sa_sigaction == ours,
            "the signal is taken"
        );
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = ours;
        // Calls that wait go on waiting.
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(signal, &action, std::ptr::null_mut())
    };
    ensure!(
        result == 0,
        "listening to a signal: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// Runs in the middle of whatever the thread does, so it neither allocates nor locks.
extern "C" fn take_down_the_stack(_: c_int) {
    // SAFETY: the pointer is to the `errno` of this thread, which the interrupted code may
    // be about to read.
    let errno = unsafe { *libc::__errno_location() };
    let mut number = 0;
    // SAFETY: nothing but the frames of this thread is read, and the closure only stores
    // numbers.
    unsafe {
        backtrace::trace_unsynchronized(|frame| {
            let Some(place) = FRAMES.get(number) else {
                return false;
            };
            place.store(frame.ip() as usize, Ordering::Relaxed);
            number += 1;
            true
        });
    }
    TAKEN.store(number + 1, Ordering::Release);
    // SAFETY: as above.
    unsafe { *libc::__errno_location() = errno };
}

fn names_of(frames: &[AtomicUsize]) -> String {
    let mut names = Vec::new();
    for frame in frames {
        let address = frame.load(Ordering::Relaxed);
        let known = names.len();
        backtrace::resolve(address as *mut c_void, |symbol| {
            let Some(name) = symbol.name() else {
                return;
            };
            let mut name: String = format!("{name:#}").chars().take(LONGEST_NAME).collect();
            if let (Some(file), Some(line)) = (symbol.filename(), symbol.lineno()) {
                name = format!("{name} at {}:{line}", file.display());
            }
            names.push(name);
        });
        if names.len() == known {
            names.push(format!("{address:#x}"));
        }
    }
    // The first ones are of the signal: its handler, and what the system calls it with.
    let of_the_signal = names
        .iter()
        .rposition(|name| name.contains("take_down_the_stack"))
        .map_or(0, |handler| handler + 2);
    let mut text = String::new();
    for (number, name) in names.iter().skip(of_the_signal).enumerate() {
        if writeln!(text, "{number:>3}: {name}").is_err() {
            break;
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[inline(never)]
    fn wait_until_the_till_opens(ready: mpsc::Sender<libc::pid_t>, opens: mpsc::Receiver<()>) {
        // SAFETY: the call takes nothing and cannot fail.
        ready.send(unsafe { libc::gettid() }).expect("a listener");
        assert!(opens.recv().is_ok(), "it goes on after the signal");
    }

    #[test]
    fn the_stack_of_a_waiting_thread_is_told() {
        let (ready, thread) = mpsc::channel();
        let (open, opens) = mpsc::channel();
        let waiting = thread::spawn(move || wait_until_the_till_opens(ready, opens));
        let thread = thread.recv().expect("the thread runs");
        // It may still be on its way from the one call to the other.
        for _ in 0..100 {
            if state_of(thread).expect("a state") == "it waits" {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(state_of(thread).expect("a state"), "it waits");
        for _ in 0..2 {
            let stack = stack_of(thread).expect("a stack");
            assert!(stack.contains("wait_until_the_till_opens"), "{stack}");
            assert!(!stack.contains("take_down_the_stack"), "{stack}");
        }
        open.send(()).expect("it still waits");
        waiting.join().expect("the end of the thread");
        stack_of(thread).expect_err("there is no such thread any more");
    }
}
