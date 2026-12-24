//! Whole-machine metrics, read straight from the kernel. Nothing here writes or signals.
#![allow(deprecated)] // libc points at mach2 for these; the definitions are identical.

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::AnyObject;
use objc2_foundation::{NSDictionary, NSNumber, NSProcessInfo, NSString};
use std::ffi::{c_char, c_void, CStr};
use std::mem::{size_of, zeroed};
use std::time::Instant;

#[derive(Clone, Default, Debug)]
pub struct Memory {
    pub total: u64,
    pub app: u64,
    pub wired: u64,
    pub compressed: u64,
    pub cached: u64,
    pub swap: u64,
    /// 1 normal, 2 warning, 4 critical.
    pub pressure: i32,
}

impl Memory {
    /// Same definition as Activity Monitor's "Memory Used".
    pub fn used(&self) -> u64 {
        self.app + self.wired + self.compressed
    }
}

#[derive(Clone, Default, Debug)]
pub struct Battery {
    pub percent: u8,
    pub charging: bool,
    pub plugged: bool,
}

#[derive(Clone, Default, Debug)]
pub struct Metrics {
    /// 0–100 across the whole machine.
    pub cpu: f64,
    pub cores: Vec<f64>,
    pub load: f64,
    pub mem: Memory,
    pub disk_total: u64,
    pub disk_free: u64,
    pub disk_read: f64,
    pub disk_write: f64,
    pub net_in: f64,
    pub net_out: f64,
    pub gpu: Option<f64>,
    pub battery: Option<Battery>,
    /// 0 nominal, 1 fair, 2 serious, 3 critical.
    pub thermal: isize,
    pub uptime: u64,
}

pub struct Sampler {
    host: libc::mach_port_t,
    ticks: Vec<[u32; 4]>,
    io: Option<(Instant, [u64; 4])>,
    last: Metrics,
}

impl Sampler {
    pub fn new() -> Self {
        // mach_host_self() hands out a new port right per call, so take exactly one.
        let host = unsafe { libc::mach_host_self() };
        let mut last = Metrics::default();
        last.mem.total = sysctl(c"hw.memsize").unwrap_or(0u64);
        Sampler { host, ticks: Vec::new(), io: None, last }
    }

    /// CPU and memory always; everything else only when `full` (the panel is open).
    pub fn sample(&mut self, full: bool) -> Metrics {
        self.cpu();
        self.memory();
        if full {
            self.disk_space();
            self.rates();
            let mut load = [0f64; 3];
            if unsafe { libc::getloadavg(load.as_mut_ptr(), 3) } > 0 {
                self.last.load = load[0];
            }
            self.last.uptime = uptime();
            autoreleasepool(|_| {
                self.last.gpu = gpu();
                self.last.battery = battery();
                self.last.thermal = NSProcessInfo::processInfo().thermalState().0;
            });
        } else {
            self.io = None;
        }
        self.last.clone()
    }

    fn cpu(&mut self) {
        let mut count: libc::natural_t = 0;
        let mut info: libc::processor_info_array_t = std::ptr::null_mut();
        let mut info_count: libc::mach_msg_type_number_t = 0;
        let now: Vec<[u32; 4]> = unsafe {
            let kr = libc::host_processor_info(
                self.host,
                libc::PROCESSOR_CPU_LOAD_INFO,
                &mut count,
                &mut info,
                &mut info_count,
            );
            if kr != libc::KERN_SUCCESS || info.is_null() {
                return;
            }
            let n = (count as usize).min(info_count as usize / 4);
            let ticks = std::slice::from_raw_parts(info as *const [u32; 4], n).to_vec();
            libc::vm_deallocate(
                libc::mach_task_self(),
                info as libc::vm_address_t,
                info_count as usize * size_of::<libc::integer_t>(),
            );
            ticks
        };
        if self.ticks.len() == now.len() {
            let (mut busy_all, mut total_all) = (0u64, 0u64);
            let cores = now.iter().zip(&self.ticks).map(|(n, p)| {
                let d: [u64; 4] = std::array::from_fn(|i| n[i].wrapping_sub(p[i]) as u64);
                let total: u64 = d.iter().sum();
                let busy = total - d[libc::CPU_STATE_IDLE as usize];
                busy_all += busy;
                total_all += total;
                percent(busy, total)
            });
            self.last.cores = cores.collect();
            self.last.cpu = percent(busy_all, total_all);
        }
        self.ticks = now;
    }

    fn memory(&mut self) {
        let m = &mut self.last.mem;
        unsafe {
            let mut vm: libc::vm_statistics64 = zeroed();
            let mut n = libc::HOST_VM_INFO64_COUNT;
            let kr = libc::host_statistics64(
                self.host,
                libc::HOST_VM_INFO64,
                &mut vm as *mut _ as libc::host_info64_t,
                &mut n,
            );
            if kr == libc::KERN_SUCCESS {
                let page = libc::vm_page_size as u64;
                m.app = (vm.internal_page_count as u64).saturating_sub(vm.purgeable_count as u64) * page;
                m.wired = vm.wire_count as u64 * page;
                m.compressed = vm.compressor_page_count as u64 * page;
                m.cached = (vm.external_page_count as u64 + vm.purgeable_count as u64) * page;
            }
        }
        if let Some(s) = sysctl::<libc::xsw_usage>(c"vm.swapusage") {
            m.swap = s.xsu_used;
        }
        m.pressure = sysctl(c"kern.memorystatus_vm_pressure_level").unwrap_or(1);
    }

    fn disk_space(&mut self) {
        unsafe {
            let mut s: libc::statfs = zeroed();
            if libc::statfs(c"/System/Volumes/Data".as_ptr(), &mut s) == 0
                || libc::statfs(c"/".as_ptr(), &mut s) == 0
            {
                self.last.disk_total = s.f_blocks * s.f_bsize as u64;
                self.last.disk_free = s.f_bavail * s.f_bsize as u64;
            }
        }
    }

    fn rates(&mut self) {
        let now = Instant::now();
        let (read, write) = autoreleasepool(|_| disk_bytes());
        let (rx, tx) = net_bytes();
        let cur = [read, write, rx, tx];
        if let Some((t, prev)) = self.io {
            let dt = now.duration_since(t).as_secs_f64().max(0.001);
            // Saturating: a counter goes backwards when a drive or interface is removed.
            let r = |i: usize| cur[i].saturating_sub(prev[i]) as f64 / dt;
            self.last.disk_read = r(0);
            self.last.disk_write = r(1);
            self.last.net_in = r(2);
            self.last.net_out = r(3);
        }
        self.io = Some((now, cur));
    }
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 * 100.0 / whole as f64 }
}

/// Reads a fixed-size value. `T` must be plain old data; a size mismatch yields `None`.
fn sysctl<T: Copy>(name: &CStr) -> Option<T> {
    unsafe {
        let mut v: T = zeroed();
        let mut len = size_of::<T>();
        let ok = libc::sysctlbyname(
            name.as_ptr(),
            &mut v as *mut T as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        ) == 0;
        (ok && len == size_of::<T>()).then_some(v)
    }
}

fn uptime() -> u64 {
    let boot = sysctl::<libc::timeval>(c"kern.boottime").map_or(0, |t| t.tv_sec as u64);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |n| n.as_secs().saturating_sub(boot))
}

/// Received/sent bytes on physical interfaces (en*); VPN tunnels would count twice.
fn net_bytes() -> (u64, u64) {
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut buf: Vec<u8>;
    unsafe {
        let mut len = 0usize;
        if libc::sysctl(mib.as_mut_ptr(), 6, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) != 0 {
            return (0, 0);
        }
        len += 4096; // Interfaces can appear between the two calls.
        buf = vec![0; len];
        if libc::sysctl(mib.as_mut_ptr(), 6, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) != 0 {
            return (0, 0);
        }
        buf.truncate(len);
    }
    let (mut rx, mut tx, mut at) = (0, 0, 0);
    while at + 4 <= buf.len() {
        let len = u16::from_ne_bytes([buf[at], buf[at + 1]]) as usize;
        if len < 4 || at + len > buf.len() {
            break;
        }
        if buf[at + 3] as i32 == libc::RTM_IFINFO2 && len >= size_of::<libc::if_msghdr2>() {
            let m: libc::if_msghdr2 = unsafe { std::ptr::read_unaligned(buf[at..].as_ptr().cast()) };
            let mut name = [0 as c_char; libc::IF_NAMESIZE];
            let named = unsafe { !libc::if_indextoname(m.ifm_index as u32, name.as_mut_ptr()).is_null() };
            if named && name[0] as u8 == b'e' && name[1] as u8 == b'n' {
                let data = m.ifm_data;
                rx += data.ifi_ibytes;
                tx += data.ifi_obytes;
            }
        }
        at += len;
    }
    (rx, tx)
}

// ---- IOKit ----

type IoObject = libc::mach_port_t;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(port: IoObject, matching: *mut c_void, iter: *mut IoObject) -> i32;
    fn IOIteratorNext(iter: IoObject) -> IoObject;
    fn IOObjectRelease(o: IoObject) -> i32;
    fn IORegistryEntryCreateCFProperty(o: IoObject, key: *const c_void, alloc: *const c_void, opts: u32) -> *mut c_void;
}

struct Service(IoObject);

impl Drop for Service {
    fn drop(&mut self) {
        unsafe { IOObjectRelease(self.0) };
    }
}

impl Service {
    fn all(class: &CStr) -> Vec<Service> {
        let mut out = Vec::new();
        unsafe {
            let mut iter = 0;
            // IOServiceGetMatchingServices consumes the matching dictionary.
            if IOServiceGetMatchingServices(0, IOServiceMatching(class.as_ptr()), &mut iter) != 0 {
                return out;
            }
            let iter = Service(iter);
            loop {
                match IOIteratorNext(iter.0) {
                    0 => break,
                    s => out.push(Service(s)),
                }
            }
        }
        out
    }

    fn property(&self, key: &str) -> Option<Retained<AnyObject>> {
        let key = NSString::from_str(key);
        // NSString is toll-free bridged to CFString; "Create" returns a +1 reference.
        unsafe {
            let p = IORegistryEntryCreateCFProperty(self.0, Retained::as_ptr(&key).cast(), std::ptr::null(), 0);
            Retained::from_raw(p.cast())
        }
    }

    fn number(&self, key: &str) -> Option<i64> {
        Some(self.property(key)?.downcast_ref::<NSNumber>()?.as_i64())
    }

    fn nested(&self, dict: &str, keys: &[&str]) -> Option<Vec<i64>> {
        let obj = self.property(dict)?;
        let d = obj.downcast_ref::<NSDictionary>()?;
        keys.iter()
            .map(|k| Some(d.objectForKey(&NSString::from_str(k))?.downcast_ref::<NSNumber>()?.as_i64()))
            .collect()
    }
}

fn disk_bytes() -> (u64, u64) {
    Service::all(c"IOBlockStorageDriver")
        .iter()
        .filter_map(|s| s.nested("Statistics", &["Bytes (Read)", "Bytes (Write)"]))
        .fold((0, 0), |(r, w), v| (r + v[0].max(0) as u64, w + v[1].max(0) as u64))
}

fn gpu() -> Option<f64> {
    Service::all(c"IOAccelerator")
        .iter()
        .filter_map(|s| s.nested("PerformanceStatistics", &["Device Utilization %"]))
        .map(|v| v[0] as f64)
        .reduce(f64::max)
}

fn battery() -> Option<Battery> {
    let all = Service::all(c"AppleSmartBattery");
    let s = all.first()?;
    let (cur, max) = (s.number("CurrentCapacity")?, s.number("MaxCapacity")?.max(1));
    let flag = |k| s.number(k).is_some_and(|v| v != 0);
    Some(Battery {
        percent: (cur * 100 / max).clamp(0, 100) as u8,
        charging: flag("IsCharging"),
        plugged: flag("ExternalConnected"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_are_plausible() {
        let mut s = Sampler::new();
        s.sample(true);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let m = s.sample(true);
        println!("{m:#?}");
        assert!((0.0..=100.0).contains(&m.cpu));
        assert!(!m.cores.is_empty());
        assert!(m.mem.used() > 0 && m.mem.used() <= m.mem.total);
        assert!(m.disk_free > 0 && m.disk_free < m.disk_total);
        assert!(m.uptime > 0);
    }
}
