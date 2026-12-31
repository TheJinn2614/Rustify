use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::Threading::GetCurrentProcess;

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
