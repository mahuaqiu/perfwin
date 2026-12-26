// sysinfo 采集器 - 进程级 CPU/内存/句柄

use sysinfo::System;
use crate::data::ProcessInfo;
use std::time::Instant;

#[cfg(target_os = "windows")]
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2};
#[cfg(target_os = "windows")]
use windows::Win32::System::Threading::{OpenProcess, GetProcessHandleCount, PROCESS_QUERY_LIMITED_INFORMATION};
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{CloseHandle, HANDLE};
#[cfg(target_os = "windows")]
use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessVmCounters};
#[cfg(target_os = "windows")]
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

/// 进程级数据采集器
pub struct SysinfoCollector {
    sys: System,
    last_refresh_time: Option<Instant>,
    cpu_count: usize,  // CPU 核数，用于计算单核 CPU 使用率
}

impl SysinfoCollector {
    pub fn new() -> Self {
        let mut sys = System::new_all();
        // 初始化时先刷新一次，让后续 cpu_usage() 有正确的基准值
        sys.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            sysinfo::ProcessRefreshKind::everything()
        );

        // 获取 CPU 核数
        let cpu_count = sys.cpus().len();

        Self {
            sys,
            last_refresh_time: Some(Instant::now()),
            cpu_count,
        }
    }

    /// 刷新进程信息（需要间隔足够才能正确计算CPU使用率）
    pub fn refresh(&mut self) {
        // sysinfo 的 cpu_usage() 需要在两次刷新之间有足够间隔
        // 如果间隔太短（< 100ms），CPU 使用率计算不准确
        let now = Instant::now();
        if let Some(last) = self.last_refresh_time {
            let elapsed = now.duration_since(last);
            if elapsed < std::time::Duration::from_millis(100) {
                // 间隔太短，跳过刷新，避免CPU使用率异常
                return;
            }
        }

        self.sys.refresh_cpu_usage();
        self.sys.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            sysinfo::ProcessRefreshKind::everything()
        );
        self.last_refresh_time = Some(now);
    }

    /// 获取系统 CPU 使用率（整机总 CPU 百分比）。
    pub fn get_cpu_percent(&mut self) -> f64 {
        self.refresh();
        self.sys.global_cpu_usage() as f64
    }
    /// 获取所有进程信息
    pub fn get_all_processes(&mut self) -> Vec<ProcessInfo> {
        self.refresh();
        self.sys.processes()
            .iter()
            .map(|(pid, proc)| {
                // 使用 Windows API 获取准确的内存数据
                let (working_set_mb, committed_mb, handle_count) = get_process_memory_info(pid.as_u32())
                    .unwrap_or((0.0, 0.0, 0));
                // sysinfo 的 cpu_usage() 返回跨所有核的总使用率
                // 任务管理器显示的是单核占比，需要除以核数
                let cpu_percent = if self.cpu_count > 0 {
                    proc.cpu_usage() as f64 / self.cpu_count as f64
                } else {
                    0.0
                };
                ProcessInfo {
                    pid: pid.as_u32(),
                    name: proc.name().to_string_lossy().to_string(),
                    cpu_percent,
                    working_set_mb,
                    committed_memory_mb: committed_mb,
                    gpu_percent: 0.0,          // PDH 采集
                    gpu_memory_mb: 0.0,        // 不需要
                    handle_count,
                }
            })
            .collect()
    }

    /// 获取指定 PID 进程信息
    pub fn get_process_by_pid(&mut self, pid: u32) -> Option<ProcessInfo> {
        self.refresh();
        let sysinfo_pid = sysinfo::Pid::from_u32(pid);
        self.sys.process(sysinfo_pid).map(|proc| {
            let (working_set_mb, committed_mb, handle_count) = get_process_memory_info(pid)
                .unwrap_or((0.0, 0.0, 0));
            let cpu_percent = if self.cpu_count > 0 {
                proc.cpu_usage() as f64 / self.cpu_count as f64
            } else {
                0.0
            };
            ProcessInfo {
                pid,
                name: proc.name().to_string_lossy().to_string(),
                cpu_percent,
                working_set_mb,
                committed_memory_mb: committed_mb,
                gpu_percent: 0.0,
                gpu_memory_mb: 0.0,
                handle_count,
            }
        })
    }

    /// 按进程名筛选
    pub fn get_processes_by_name(&mut self, name: &str) -> Vec<ProcessInfo> {
        self.refresh();
        self.sys.processes()
            .iter()
            .filter(|(_, proc)| proc.name() == name)
            .map(|(pid, proc)| {
                let (working_set_mb, committed_mb, handle_count) = get_process_memory_info(pid.as_u32())
                    .unwrap_or((0.0, 0.0, 0));
                let cpu_percent = if self.cpu_count > 0 {
                    proc.cpu_usage() as f64 / self.cpu_count as f64
                } else {
                    0.0
                };
                ProcessInfo {
                    pid: pid.as_u32(),
                    name: proc.name().to_string_lossy().to_string(),
                    cpu_percent,
                    working_set_mb,
                    committed_memory_mb: committed_mb,
                    gpu_percent: 0.0,
                    gpu_memory_mb: 0.0,
                    handle_count,
                }
            })
            .collect()
    }

    }

impl Default for SysinfoCollector {
    fn default() -> Self {
        Self::new()
    }
}

/// NtQueryInformationProcess(ProcessVmCounters) 输出缓冲区的槽位数，每槽一个 usize（x64 下共 112 字节）。
/// 槽位依次为 PeakVirtualSize, VirtualSize, PageFaultCount, PeakWorkingSetSize, WorkingSetSize,
/// 4 个 Quota, PagefileUsage, PeakPagefileUsage, PrivateUsage, PrivateWorkingSetSize, SharedCommitUsage
#[cfg(target_os = "windows")]
const PROCESS_VM_COUNTERS_SLOTS: usize = 14;
/// PrivateWorkingSetSize 所在槽位（x64 下偏移 96 字节）
#[cfg(target_os = "windows")]
const VM_COUNTERS_PRIVATE_WORKING_SET_SLOT: usize = 12;

/// 用 NtQueryInformationProcess(ProcessVmCounters) 补取私有工作集（字节）。
/// 仅在 GetProcessMemoryInfo(EX2) 取不到 PrivateWorkingSetSize 时调用
#[cfg(target_os = "windows")]
fn query_private_working_set_size(handle: HANDLE) -> Option<usize> {
    let mut vm_counters = [0usize; PROCESS_VM_COUNTERS_SLOTS];
    let size = std::mem::size_of_val(&vm_counters) as u32;
    let mut return_length = 0u32;
    // windows crate 0.58 的 NTSTATUS 是裸 i32，NT_SUCCESS 即 >= 0
    let status = unsafe {
        NtQueryInformationProcess(handle, ProcessVmCounters, vm_counters.as_mut_ptr() as *mut _, size, &mut return_length)
    };
    // 内核不认识该长度时返回 STATUS_INFO_LENGTH_MISMATCH，此时放弃补取
    if status.0 >= 0 && return_length >= size {
        Some(vm_counters[VM_COUNTERS_PRIVATE_WORKING_SET_SLOT])
    } else {
        None
    }
}

/// 获取进程私有工作集、提交内存和句柄数（Windows API）
/// 返回 (private_working_set_mb, committed_mb, handle_count)
/// 私有工作集 = 任务管理器进程页显示的"内存"
#[cfg(target_os = "windows")]
pub fn get_process_memory_info(pid: u32) -> Option<(f64, f64, u32)> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
    let handle = handle.ok()?;
    if handle.is_invalid() {
        return None;
    }

    // 使用 EX2 结构体获取私有工作集
    let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
    counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
    let memory_result = unsafe {
        GetProcessMemoryInfo(handle, &mut counters as *mut _ as *mut _, counters.cb)
    };

    // 获取句柄数
    let mut handle_count = 0u32;
    let handle_result = unsafe { GetProcessHandleCount(handle, &mut handle_count) };

    // 部分早期 Win10 上 EX2 调用成功但 PrivateWorkingSetSize 恒为 0（PrivateUsage 正常），
    // 此时改从 NtQueryInformationProcess(ProcessVmCounters) 补取；正常系统 EX2 直接有值，不会触发
    let mut private_working_set_size = counters.PrivateWorkingSetSize;
    if memory_result.is_ok() && private_working_set_size == 0 && counters.PrivateUsage > 0 {
        if let Some(value) = query_private_working_set_size(handle) {
            private_working_set_size = value;
        }
    }

    unsafe { let _ = CloseHandle(handle); };

    if memory_result.is_ok() && handle_result.is_ok() {
        // PrivateWorkingSetSize = 私有工作集，任务管理器显示的 "内存"
        let private_working_set_mb = private_working_set_size as f64 / 1024.0 / 1024.0;
        // PrivateUsage = 提交内存（私有内存），任务管理器显示的 "提交大小"
        let committed_mb = counters.PrivateUsage as f64 / 1024.0 / 1024.0;
        Some((private_working_set_mb, committed_mb, handle_count))
    } else {
        None
    }
}

/// 非 Windows 平台的占位实现
#[cfg(not(target_os = "windows"))]
pub fn get_process_memory_info(_pid: u32) -> Option<(f64, f64, u32)> {
    None
}

/// 获取系统提交内存信息（Windows API）
/// 返回 (committed_mb, committed_limit_mb)
/// 提交内存 = TotalPageFile - AvailPageFile
/// 提交内存上限 = TotalPageFile
#[cfg(target_os = "windows")]
pub fn get_system_committed_memory() -> (f64, f64) {
    let mut status = MEMORYSTATUSEX::default();
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;

    let result = unsafe { GlobalMemoryStatusEx(&mut status) };

    if result.is_ok() {
        // ullTotalPageFile: 页面文件总量（物理内存 + 页面文件）
        // ullAvailPageFile: 可用页面文件
        // 提交内存 = 已提交的页面文件 = TotalPageFile - AvailPageFile
        let committed_limit_mb = status.ullTotalPageFile as f64 / 1024.0 / 1024.0;
        let committed_mb = (status.ullTotalPageFile - status.ullAvailPageFile) as f64 / 1024.0 / 1024.0;
        (committed_mb, committed_limit_mb)
    } else {
        (0.0, 0.0)
    }
}

/// 非 Windows 平台的占位实现
#[cfg(not(target_os = "windows"))]
pub fn get_system_committed_memory() -> (f64, f64) {
    (0.0, 0.0)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    /// 两条路径两次调用之间进程可能恰好分配/释放了页面，允许的采样偏差上限
    const SKEW_TOLERANCE: usize = 4 * 1024 * 1024;

    /// GetProcessMemoryInfo(EX2) 的 PrivateWorkingSetSize
    fn ex2_private_working_set_size(handle: HANDLE) -> Option<usize> {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        unsafe { GetProcessMemoryInfo(handle, &mut counters as *mut _ as *mut _, counters.cb) }.ok()?;
        Some(counters.PrivateWorkingSetSize)
    }

    /// NtQueryInformationProcess(ProcessVmCounters) 缓冲区布局：x64 下 112 字节，槽 12 偏移 96
    #[test]
    fn nt_vm_counters_private_working_set_slot_layout() {
        if cfg!(target_pointer_width = "64") {
            assert_eq!(PROCESS_VM_COUNTERS_SLOTS * std::mem::size_of::<usize>(), 112);
            assert_eq!(VM_COUNTERS_PRIVATE_WORKING_SET_SLOT * std::mem::size_of::<usize>(), 96);
        }
    }

    /// 正常系统上补取路径与 EX2 取到的私有工作集应一致：对比当前进程和运行中的 chrome.exe
    #[test]
    fn nt_query_private_working_set_size_matches_ex2() {
        let mut pids = vec![std::process::id()];
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            sysinfo::ProcessRefreshKind::everything()
        );
        pids.extend(
            sys.processes()
                .iter()
                .filter(|(_, proc)| proc.name().to_string_lossy().eq_ignore_ascii_case("chrome.exe"))
                .map(|(pid, _)| pid.as_u32()),
        );

        let mut compared = 0;
        for pid in pids {
            let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
                continue;  // 进程已退出或无权限
            };
            let mut sample = None;
            for _ in 0..5 {
                if let (Some(ex2), Some(nt)) = (ex2_private_working_set_size(handle), query_private_working_set_size(handle)) {
                    sample = Some((ex2, nt));
                    if ex2 == nt {
                        break;
                    }
                }
            }
            unsafe { let _ = CloseHandle(handle); };
            let (ex2, nt) = sample.expect("EX2 与 NtQueryInformationProcess 均应成功");
            println!("pid {pid}: EX2.PrivateWorkingSetSize={ex2}, NT 槽12={nt}");
            // 正常系统两者相等；早期 Win10 异常系统上 EX2 恒为 0，此时要求补取路径能取到值
            let anomaly_handled = ex2 == 0 && nt > 0;
            assert!(anomaly_handled || ex2.abs_diff(nt) <= SKEW_TOLERANCE,
                    "pid {pid}: EX2 与 NT 补取的私有工作集不一致: {ex2} vs {nt}");
            compared += 1;
        }
        assert!(compared >= 1);
    }
}