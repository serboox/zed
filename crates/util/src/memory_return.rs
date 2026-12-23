/// How much the process has to have grown before its free memory is looked for.
const GROWTH_WORTH_GIVING_BACK: u64 = 128 * 1024 * 1024;
/// How little resident memory changes between two looks when nothing heavy is running.
const QUIET_DELTA: u64 = 16 * 1024 * 1024;
/// How many looks it is put off for while somebody works in the editor.
const LOOKS_PUT_OFF: u32 = 20;

/// Decides when the allocator is asked to return the memory it holds free.
///
/// glibc keeps an arena for nearly every thread, and what a pass over a project frees
/// stays in them: measured on a day's session, 1.1 GB of 1.5 GB. Returning it walks
/// every arena, so it is done after a growth has ended and not on a schedule. Each arena
/// is locked meanwhile, and that of the main thread was for up to 70 ms: this is why it
/// waits until nobody looks at the editor, though not for ever.
#[derive(Default)]
pub struct MemoryReturn {
    last_look: Option<u64>,
    after_the_last: u64,
    put_off: u32,
}

impl MemoryReturn {
    /// Whether there may be enough to return, so whether it matters if the editor is in
    /// use.
    pub fn has_grown(&self, resident: u64) -> bool {
        resident >= self.after_the_last + GROWTH_WORTH_GIVING_BACK
    }

    /// To be asked at every look at the resident memory.
    pub fn is_due(&mut self, resident: u64, is_in_use: bool) -> bool {
        let is_quiet = self
            .last_look
            .replace(resident)
            .is_some_and(|before| resident.abs_diff(before) <= QUIET_DELTA);
        if !self.has_grown(resident) {
            self.put_off = 0;
            return false;
        }
        if is_quiet && (!is_in_use || self.put_off >= LOOKS_PUT_OFF) {
            return true;
        }
        self.put_off += 1;
        false
    }

    pub fn done(&mut self, resident: u64) {
        self.last_look = Some(resident);
        self.after_the_last = resident;
        self.put_off = 0;
    }
}

/// Returns whether the allocator had anything to give back.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn give_free_memory_back() -> bool {
    // SAFETY: takes no pointers, and glibc locks each arena while it looks at it.
    unsafe { libc::malloc_trim(0) != 0 }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn give_free_memory_back() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn free_memory_is_returned_once_after_each_growth_and_not_during_it() {
        let mut memory_return = MemoryReturn::default();
        let mut is_due = |resident: u64| {
            let is_due = memory_return.is_due(resident * MIB, false);
            if is_due {
                memory_return.done((resident - 200) * MIB);
            }
            is_due
        };
        assert!(!is_due(400), "one look tells nothing");
        assert!(!is_due(900), "it is still growing");
        assert!(is_due(905));
        assert!(!is_due(705), "what is in use is not asked for again");
        assert!(!is_due(710));
        assert!(!is_due(800), "too little to look for");
        assert!(!is_due(800));
        assert!(!is_due(900));
        assert!(is_due(900));
    }

    #[test]
    fn it_waits_while_the_editor_is_in_use_but_not_for_ever() {
        let mut memory_return = MemoryReturn::default();
        for look in 0..LOOKS_PUT_OFF {
            assert!(!memory_return.is_due(900 * MIB, true), "look {look}");
        }
        assert!(memory_return.is_due(900 * MIB, true));
        memory_return.done(400 * MIB);

        assert!(!memory_return.is_due(900 * MIB, true));
        assert!(!memory_return.is_due(900 * MIB, true));
        assert!(memory_return.is_due(900 * MIB, false), "nobody looks at it");
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn what_other_threads_freed_goes_back_to_the_system() {
        fn resident() -> u64 {
            let pages = std::fs::read_to_string("/proc/self/statm")
                .expect("statm")
                .split_whitespace()
                .nth(1)
                .and_then(|pages| pages.parse::<u64>().ok())
                .expect("the resident pages");
            pages * 4096
        }
        let threads: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    // Small blocks between long-lived ones, which keep the arena from
                    // shrinking by itself.
                    let mut blocks: Vec<Vec<u8>> = (0..40_000).map(|_| vec![1; 1024]).collect();
                    let kept: Vec<Vec<u8>> = (0..64).map(|_| vec![1; 64]).collect();
                    blocks.clear();
                    kept
                })
            })
            .collect();
        let _kept: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().expect("it ends"))
            .collect();
        let before = resident();
        assert!(give_free_memory_back());
        assert!(
            resident() + 32 * MIB < before,
            "{} MiB before, {} MiB after",
            before / MIB,
            resident() / MIB
        );
    }
}
