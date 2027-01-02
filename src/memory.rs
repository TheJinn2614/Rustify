use windows::Win32::System::Memory::{GetProcessHeap, HeapCompact, HEAP_FLAGS};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, SetProcessWorkingSetSize, SetThreadPriority,
    THREAD_MODE_BACKGROUND_BEGIN,
};

/// Gives Windows back the RAM that isn't in use, such as what only starting up needed. Anything
/// that is needed after all comes straight back.
pub fn tidy() {
    unsafe {
        if let Ok(heap) = GetProcessHeap() {
            HeapCompact(heap, HEAP_FLAGS(0));
        }
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Bytes of RAM this process uses, as Task Manager counts it.
pub fn used() -> Option<usize> {
    let mut info = PROCESS_MEMORY_COUNTERS_EX2::default();
    let size = std::mem::size_of_val(&info) as u32;
    let pointer = (&raw mut info).cast::<PROCESS_MEMORY_COUNTERS>();
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), pointer, size) }.ok()?;
    // Older versions of Windows 10 leave this one empty.
    match info.PrivateWorkingSetSize {
        0 => Some(info.WorkingSetSize),
        private => Some(private),
    }
}

/// Makes this thread leave the processor and the disk to everything else.
pub fn step_back() {
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}
