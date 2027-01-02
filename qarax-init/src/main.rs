mod agent;
mod files;
mod fork_point;
mod forward;
mod identity;
mod processes;
mod trust;
mod user;

use std::ffi::CString;
use std::io::Read;
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::fs::fchown;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use nix::mount::{MsFlags, mount};
use nix::sys::resource::{Resource, getrlimit, setrlimit};
use nix::sys::signal::{Signal, kill};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socket};
use nix::sys::wait::{Id, WaitPidFlag, waitid, waitpid};
use nix::unistd::{ForkResult, Pid, fork};
use serde::Deserialize;

use crate::agent::NicAddress;
use crate::fork_point::ForkPoint;
use crate::processes::Processes;

/// Where the guest agent keeps its processes' output, on a tmpfs of its own.
const PROCESSES_DIR: &str = "/run/qarax/processes";
/// The most memory that output takes: an eighth of the guest's, up to this.
const MAX_OUTPUT_SPACE: u64 = 64 << 20;

/// How long processes get between SIGTERM and SIGKILL when the VM shuts down,
/// as with `docker stop`. Below qarax-node's graceful stop timeout, so the
/// guest powers itself off before the node forces it.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
// From linux/input-event-codes.h.
const EV_KEY: u16 = 0x01;
const KEY_POWER: u16 = 116;

/// How a shutdown ends.
#[derive(Clone, Copy, Debug)]
enum Ending {
    PowerOff,
    /// For a Firecracker guest, which can't power off, only halt, but whose
    /// VMM exits when it reboots.
    Reboot,
}

/// Set, to how it ends, once a shutdown starts. From then on the main loop
/// keeps reaping when the workload exits, and ends the VM once nothing is left.
static SHUTDOWN: OnceLock<Ending> = OnceLock::new();

#[derive(Deserialize, Default)]
struct Config {
    #[serde(default)]
    entrypoint: Vec<String>,
    #[serde(default)]
    cmd: Vec<String>,
    #[serde(default)]
    env: Vec<String>,
    /// The image's working directory, where the entrypoint and the agent's
    /// processes start.
    #[serde(default)]
    working_dir: Option<String>,
    /// The image's user, whom the entrypoint and the agent's processes run
    /// as.
    #[serde(default)]
    user: Option<String>,
    /// A CA for the guest's programs to trust, in PEM.
    #[serde(default)]
    trusted_ca: Option<String>,
}

fn log(msg: impl AsRef<str>) {
    let line = format!("<6>qarax-init: {}\n", msg.as_ref());
    let _ = std::fs::write("/dev/kmsg", line.as_bytes());
    eprintln!("qarax-init: {}", msg.as_ref());
}

fn try_mount(fstype: &str, target: &str, flags: MsFlags, options: Option<&str>) {
    let result = mount(Some(fstype), target, Some(fstype), flags, options);
    if let Err(e) = result
        && e != nix::errno::Errno::EBUSY
    {
        log(format!("warning: mount {fstype} on {target} failed: {e}"));
    }
}

/// Mount what container runtimes give a container besides /proc, /sys and
/// /dev, with their options, for the software in images that counts on it:
/// pseudo-terminals, POSIX shared memory and semaphores, POSIX message queues
/// and cgroups. A VM's own kernel may lack some, so a failure is only logged.
///
/// /dev/ptmx needs no link to pts/ptmx: devtmpfs has the kernel's own node,
/// which opens the devpts mounted beside it. /dev/shm is not held to Docker's
/// 64 MiB, too little for Chromium, but to the tmpfs default of half the
/// guest's memory.
fn mount_container_filesystems() {
    let no_exec = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC;
    let no_dev = no_exec | MsFlags::MS_NODEV;
    for (fstype, target, flags, options) in [
        (
            "devpts",
            "/dev/pts",
            no_exec,
            Some("ptmxmode=0666,mode=0620,gid=5"),
        ),
        ("tmpfs", "/dev/shm", no_dev, Some("mode=1777")),
        ("mqueue", "/dev/mqueue", no_dev, None),
        ("cgroup2", "/sys/fs/cgroup", no_dev, None),
    ] {
        // Without the directory, the mount fails and says so.
        let _ = std::fs::create_dir_all(target);
        try_mount(fstype, target, flags, options);
    }
}

fn setup_loopback() {
    let fd = match nix::sys::socket::socket(
        nix::sys::socket::AddressFamily::Inet,
        nix::sys::socket::SockType::Datagram,
        nix::sys::socket::SockFlag::empty(),
        None,
    ) {
        Ok(f) => f,
        Err(e) => {
            log(format!("warning: loopback setup: socket: {e}"));
            return;
        }
    };

    let mut ifreq: libc::ifreq = unsafe { std::mem::zeroed() };
    let name = b"lo\0";
    unsafe {
        std::ptr::copy_nonoverlapping(
            name.as_ptr() as *const libc::c_char,
            ifreq.ifr_name.as_mut_ptr(),
            name.len(),
        );

        if libc::ioctl(
            fd.as_raw_fd(),
            libc::SIOCGIFFLAGS as libc::c_int,
            &mut ifreq,
        ) < 0
        {
            log(format!(
                "warning: loopback SIOCGIFFLAGS: {}",
                std::io::Error::last_os_error()
            ));
            return;
        }

        ifreq.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;

        if libc::ioctl(
            fd.as_raw_fd(),
            libc::SIOCSIFFLAGS as libc::c_int,
            &mut ifreq,
        ) < 0
        {
            log(format!(
                "warning: loopback SIOCSIFFLAGS: {}",
                std::io::Error::last_os_error()
            ));
            return;
        }
    }

    log("loopback interface up");
}

fn parse_cmdline_value(cmdline: &str, key: &str) -> Option<String> {
    cmdline
        .split_whitespace()
        .find_map(|param| param.strip_prefix(key).map(|value| value.to_string()))
}

fn parse_cmdline_param(key: &str) -> Option<String> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok()?;
    parse_cmdline_value(&cmdline, key)
}

fn parse_root_device() -> Option<String> {
    parse_cmdline_param("root=")
}

fn parse_root_fstype() -> String {
    parse_cmdline_param("rootfstype=").unwrap_or_else(|| "ext4".to_string())
}

fn parse_upper_device() -> Option<String> {
    parse_cmdline_param("qarax.upper=")
}

fn parse_upper_fstype() -> String {
    parse_cmdline_param("qarax.upper_fstype=").unwrap_or_else(|| "ext4".to_string())
}

/// The config the node put in the VM's initramfs, read where the workload
/// will find it once the root is switched.
const CONFIG_PATH: &str = "/.qarax-config.json";

/// Mount options for the root overlayfs. Disable `metacopy` explicitly so upper
/// files always hold full data regardless of guest kernel Kconfig; directory
/// renames (`redirect_dir`) are supported and followed natively by the host
/// read-only overlay mount during VM commit.
const OVERLAY_OPTS: &str = "lowerdir=/lower,upperdir=/upper/data,workdir=/upper/work,metacopy=off";

/// Mount `root_dev`, an EROFS image, as the root: read-only at /lower, under
/// an overlay whose upper is either `upper_dev` (an ext4 disk for persistent
/// or large scratch writes) or a tmpfs in guest memory.
///
/// The initramfs, which holds the workload's config, is out of reach after
/// the switch, so the config is copied into the overlay first.
fn mount_overlay_root(
    root_dev: &str,
    root_flags: Option<&str>,
    upper_dev: Option<&str>,
    upper_fstype: &str,
) -> Result<(), String> {
    for dir in ["/lower", "/upper"] {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {dir}: {e}"))?;
    }
    mount(
        Some(root_dev),
        "/lower",
        Some("erofs"),
        MsFlags::MS_RDONLY,
        root_flags,
    )
    .map_err(|e| format!("mount {root_dev} (erofs) on /lower: {e}"))?;

    if let Some(dev) = upper_dev {
        wait_for_root_device(dev);
        mount(
            Some(dev),
            "/upper",
            Some(upper_fstype),
            MsFlags::empty(),
            None::<&str>,
        )
        .map_err(|e| format!("mount {dev} ({upper_fstype}) on /upper: {e}"))?;
    } else {
        mount(
            Some("tmpfs"),
            "/upper",
            Some("tmpfs"),
            MsFlags::empty(),
            Some("mode=0755"),
        )
        .map_err(|e| format!("mount tmpfs on /upper: {e}"))?;
    }

    for dir in ["/upper/data", "/upper/work"] {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {dir}: {e}"))?;
    }

    mount(
        Some("overlay"),
        "/newroot",
        Some("overlay"),
        MsFlags::empty(),
        Some(OVERLAY_OPTS),
    )
    .map_err(|e| format!("mount overlay on /newroot: {e}"))?;

    // An image need not have the mount points the switch moves /dev, /proc
    // and /sys onto; the overlay can take them.
    for dir in ["/newroot/dev", "/newroot/proc", "/newroot/sys"] {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {dir}: {e}"))?;
    }
    if std::path::Path::new(CONFIG_PATH).exists() {
        std::fs::copy(CONFIG_PATH, format!("/newroot{CONFIG_PATH}"))
            .map_err(|e| format!("copy {CONFIG_PATH} into the overlay: {e}"))?;
    }
    Ok(())
}

/// Wait for `root_dev` to appear. The kernel can start /init before it
/// does: libnvdimm adds its disks asynchronously, outside the work the kernel
/// waits for before starting init, and a pmem disk is added only once the
/// driver has read the start of its image, which takes as long as the host
/// takes to serve those pages. As with the kernel's `rootwait`, there is no
/// time limit.
fn wait_for_root_device(root_dev: &str) {
    let path = std::path::Path::new(root_dev);
    if path.exists() {
        return;
    }
    log(format!("waiting for {root_dev}"));
    let started = std::time::Instant::now();
    while !path.exists() {
        thread::sleep(Duration::from_millis(10));
    }
    log(format!(
        "{root_dev} appeared after {} ms",
        started.elapsed().as_millis()
    ));
}

fn maybe_switch_root() -> bool {
    if std::path::Path::new("/.qarax-init").exists() {
        return false;
    }

    let root_dev = match parse_root_device() {
        Some(dev) => dev,
        None => {
            log("no root= on cmdline, staying on initramfs");
            return false;
        }
    };
    let root_fstype = parse_root_fstype();
    let root_flags = parse_cmdline_param("rootflags=");

    log(format!("switching root to {root_dev} ({root_fstype})"));
    wait_for_root_device(&root_dev);

    let _ = std::fs::create_dir_all("/newroot");
    // EROFS is read-only, so it gets a writable overlay on top.
    let mounted = if root_fstype == "erofs" {
        let upper_dev = parse_upper_device();
        let upper_fstype = parse_upper_fstype();
        mount_overlay_root(
            &root_dev,
            root_flags.as_deref(),
            upper_dev.as_deref(),
            &upper_fstype,
        )
    } else {
        mount(
            Some(root_dev.as_str()),
            "/newroot",
            Some(root_fstype.as_str()),
            MsFlags::empty(),
            root_flags.as_deref(),
        )
        .map_err(|e| format!("failed to mount {root_dev} ({root_fstype}) on /newroot: {e}"))
    };
    if let Err(e) = mounted {
        log(e);
        return false;
    }

    for (src, dst) in [
        ("/dev", "/newroot/dev"),
        ("/proc", "/newroot/proc"),
        ("/sys", "/newroot/sys"),
    ] {
        if std::path::Path::new(dst).exists()
            && let Err(e) = mount(Some(src), dst, None::<&str>, MsFlags::MS_MOVE, None::<&str>)
        {
            log(format!("warning: move mount {src} -> {dst}: {e}"));
        }
    }

    if let Err(e) = std::env::set_current_dir("/newroot") {
        log(format!("chdir /newroot failed: {e}"));
        return false;
    }

    if let Err(e) = mount(Some("."), "/", None::<&str>, MsFlags::MS_MOVE, None::<&str>) {
        log(format!("mount --move . / failed: {e}"));
        return false;
    }

    let dot = std::ffi::CString::new(".").unwrap();
    if unsafe { libc::chroot(dot.as_ptr()) } != 0 {
        log(format!(
            "chroot failed: {}",
            std::io::Error::last_os_error()
        ));
        return false;
    }

    let _ = std::env::set_current_dir("/");
    log("switch_root complete");
    true
}

/// See [`ControlRequest::Forked`].
fn resume_as_fork(entropy_hex: &str, unix_time_ns: u64) -> Result<(), String> {
    let entropy = decode_hex(entropy_hex).ok_or("the entropy is not hex")?;
    add_entropy_and_reseed(&entropy).map_err(|e| format!("reseeding the random generator: {e}"))?;
    set_realtime_clock(unix_time_ns).map_err(|e| format!("setting the clock: {e}"))?;
    Ok(())
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

/// Credit `entropy` to the kernel's input pool, then reseed its CRNG from
/// the pool now rather than at its next scheduled reseed, which could be a
/// minute away.
fn add_entropy_and_reseed(entropy: &[u8]) -> std::io::Result<()> {
    // From <linux/random.h>: _IOW('R', 0x03, int[2]) and _IO('R', 0x07).
    const RNDADDENTROPY: libc::Ioctl = 0x4008_5203;
    const RNDRESEEDCRNG: libc::Ioctl = 0x5207;
    const MAX_BYTES: usize = 256;
    /// `struct rand_pool_info` with room for `MAX_BYTES`.
    #[repr(C)]
    struct RandPoolInfo {
        entropy_count: libc::c_int,
        buf_size: libc::c_int,
        buf: [u8; MAX_BYTES],
    }

    if entropy.len() > MAX_BYTES {
        return Err(std::io::Error::other(format!(
            "{} bytes of entropy, more than {MAX_BYTES}",
            entropy.len()
        )));
    }
    let mut info = RandPoolInfo {
        entropy_count: (entropy.len() * 8) as libc::c_int,
        buf_size: entropy.len() as libc::c_int,
        buf: [0; MAX_BYTES],
    };
    info.buf[..entropy.len()].copy_from_slice(entropy);

    let urandom = std::fs::File::open("/dev/urandom")?;
    // SAFETY: `info` is a valid rand_pool_info whose buf holds buf_size bytes,
    // and both ioctls only read their argument.
    if unsafe { libc::ioctl(urandom.as_raw_fd(), RNDADDENTROPY, &info) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::ioctl(urandom.as_raw_fd(), RNDRESEEDCRNG) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn set_realtime_clock(unix_time_ns: u64) -> std::io::Result<()> {
    // SAFETY: an all-zero timespec is valid; the fields are set below.
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    time.tv_sec = (unix_time_ns / 1_000_000_000) as _;
    time.tv_nsec = (unix_time_ns % 1_000_000_000) as _;
    // SAFETY: `time` is a valid timespec.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Give each of `nics` its fork's MAC and address in place of its source's.
fn readdress(nics: &[NicAddress]) -> Result<(), String> {
    // Before any interface goes down, which drops the routes through it.
    let routes = std::fs::read_to_string("/proc/net/route")
        .map_err(|e| format!("reading the routes: {e}"))?;
    let socket = socket(
        AddressFamily::Inet,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .map_err(|e| format!("socket: {e}"))?;
    for nic in nics {
        let name = interface_with_mac(&nic.from)?;
        let mac = parse_mac(&nic.mac).ok_or_else(|| format!("{:?} is not a MAC", nic.mac))?;
        let gateways = default_gateways(&routes, &name);
        readdress_interface(socket.as_raw_fd(), &name, mac, nic, &gateways)
            .map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(())
}

fn interface_with_mac(mac: &str) -> Result<String, String> {
    let interfaces = std::fs::read_dir("/sys/class/net")
        .map_err(|e| format!("listing the network interfaces: {e}"))?;
    interfaces
        .flatten()
        .find(|interface| {
            std::fs::read_to_string(interface.path().join("address"))
                .is_ok_and(|address| address.trim().eq_ignore_ascii_case(mac))
        })
        .map(|interface| interface.file_name().to_string_lossy().into_owned())
        .ok_or_else(|| format!("no network interface has MAC {mac}"))
}

fn parse_mac(mac: &str) -> Option<[u8; 6]> {
    let bytes: Vec<u8> = mac
        .split(':')
        .map(|byte| u8::from_str_radix(byte, 16).ok())
        .collect::<Option<_>>()?;
    bytes.try_into().ok()
}

/// The gateways of `interface`'s default routes in `routes`, the text of
/// /proc/net/route.
fn default_gateways(routes: &str, interface: &str) -> Vec<Ipv4Addr> {
    routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            // Iface Destination Gateway Flags RefCnt Use Metric Mask ...
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [iface, destination, gateway, flags, _, _, _, mask, ..] = fields.as_slice() else {
                return None;
            };
            let flags = u16::from_str_radix(flags, 16).ok()?;
            let default = *iface == interface
                && *destination == "00000000"
                && *mask == "00000000"
                && flags & libc::RTF_GATEWAY != 0;
            // The address as the kernel holds it, printed as a native integer.
            let gateway = u32::from_str_radix(gateway, 16).ok()?;
            default.then(|| Ipv4Addr::from(gateway.to_ne_bytes()))
        })
        .collect()
}

/// Take `name` down, give it `nic`'s MAC and address, bring it up, and
/// route the default traffic through `gateways` again.
fn readdress_interface(
    fd: RawFd,
    name: &str,
    mac: [u8; 6],
    nic: &NicAddress,
    gateways: &[Ipv4Addr],
) -> std::io::Result<()> {
    /// The kernel's `struct rtentry` (<linux/route.h>), which only some
    /// targets' libc has.
    #[repr(C)]
    struct RtEntry {
        rt_pad1: libc::c_ulong,
        rt_dst: libc::sockaddr,
        rt_gateway: libc::sockaddr,
        rt_genmask: libc::sockaddr,
        rt_flags: libc::c_ushort,
        rt_pad2: libc::c_short,
        rt_pad3: libc::c_ulong,
        rt_pad4: *mut libc::c_void,
        rt_metric: libc::c_short,
        rt_dev: *mut libc::c_char,
        rt_mtu: libc::c_ulong,
        rt_window: libc::c_ulong,
        rt_irtt: libc::c_ushort,
    }

    let c_name = CString::new(name).map_err(std::io::Error::other)?;
    if c_name.as_bytes_with_nul().len() > libc::IFNAMSIZ {
        return Err(std::io::Error::other("interface name too long"));
    }
    // SAFETY: an all-zero ifreq is valid; the name is set below.
    let mut ifreq: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in ifreq.ifr_name.iter_mut().zip(c_name.as_bytes()) {
        *dst = *src as libc::c_char;
    }

    ioctl(fd, libc::SIOCGIFFLAGS as libc::Ioctl, &mut ifreq)?;
    // SAFETY: SIOCGIFFLAGS filled in the flags.
    let flags = unsafe { ifreq.ifr_ifru.ifru_flags };
    // Down first: Firecracker's virtio-net can't change a running NIC's MAC.
    ifreq.ifr_ifru.ifru_flags = flags & !(libc::IFF_UP as libc::c_short);
    ioctl(fd, libc::SIOCSIFFLAGS as libc::Ioctl, &mut ifreq)?;

    // SAFETY: an all-zero sockaddr is valid; its family and bytes are set below.
    let mut hwaddr: libc::sockaddr = unsafe { std::mem::zeroed() };
    hwaddr.sa_family = libc::ARPHRD_ETHER;
    for (dst, src) in hwaddr.sa_data.iter_mut().zip(mac) {
        *dst = src as libc::c_char;
    }
    ifreq.ifr_ifru.ifru_hwaddr = hwaddr;
    ioctl(fd, libc::SIOCSIFHWADDR as libc::Ioctl, &mut ifreq)?;
    ifreq.ifr_ifru.ifru_addr = sockaddr_of(nic.ip);
    ioctl(fd, libc::SIOCSIFADDR as libc::Ioctl, &mut ifreq)?;
    ifreq.ifr_ifru.ifru_netmask = sockaddr_of(nic.mask);
    ioctl(fd, libc::SIOCSIFNETMASK as libc::Ioctl, &mut ifreq)?;

    ifreq.ifr_ifru.ifru_flags = flags | libc::IFF_UP as libc::c_short;
    ioctl(fd, libc::SIOCSIFFLAGS as libc::Ioctl, &mut ifreq)?;

    for gateway in gateways {
        let mut route = RtEntry {
            rt_pad1: 0,
            rt_dst: sockaddr_of(Ipv4Addr::UNSPECIFIED),
            rt_gateway: sockaddr_of(*gateway),
            rt_genmask: sockaddr_of(Ipv4Addr::UNSPECIFIED),
            rt_flags: libc::RTF_UP | libc::RTF_GATEWAY,
            rt_pad2: 0,
            rt_pad3: 0,
            rt_pad4: std::ptr::null_mut(),
            rt_metric: 0,
            rt_dev: c_name.as_ptr() as *mut libc::c_char,
            rt_mtu: 0,
            rt_window: 0,
            rt_irtt: 0,
        };
        ioctl(fd, libc::SIOCADDRT as libc::Ioctl, &mut route)?;
    }
    Ok(())
}

fn sockaddr_of(ip: Ipv4Addr) -> libc::sockaddr {
    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(ip.octets()),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: both are 16 bytes: the socket API passes a sockaddr_in as a sockaddr.
    unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(addr) }
}

/// An ioctl whose argument is `arg`.
fn ioctl<T>(fd: RawFd, request: libc::Ioctl, arg: &mut T) -> std::io::Result<()> {
    // SAFETY: each caller passes the struct its request reads or writes.
    if unsafe { libc::ioctl(fd, request, arg as *mut T) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Watch the input devices for the power button. qarax-node stops a Cloud
/// Hypervisor VM by pressing it (`vm.power-button`), and the kernel reports
/// the ACPI button as a KEY_POWER press.
fn spawn_power_button_watchers() {
    let devices = match std::fs::read_dir("/dev/input") {
        Ok(devices) => devices,
        Err(e) => {
            log(format!(
                "warning: no input devices ({e}), the power button won't shut the VM down"
            ));
            return;
        }
    };
    for device in devices.flatten() {
        if !device.file_name().to_string_lossy().starts_with("event") {
            continue;
        }
        match std::fs::File::open(device.path()) {
            Ok(file) => {
                thread::spawn(move || watch_power_button(file));
            }
            Err(e) => log(format!("warning: open {}: {e}", device.path().display())),
        }
    }
}

fn watch_power_button(mut device: std::fs::File) {
    let mut event = [0u8; std::mem::size_of::<libc::input_event>()];
    // evdev reads always return whole events.
    while device.read_exact(&mut event).is_ok() {
        // SAFETY: input_event is plain data, and `event` holds one in full.
        let event: libc::input_event = unsafe { std::ptr::read_unaligned(event.as_ptr().cast()) };
        if event.type_ == EV_KEY && event.code == KEY_POWER && event.value == 1 {
            shut_down("power button pressed", Ending::PowerOff);
        }
    }
}

/// Stop every process and power the VM off. Processes get SIGTERM and
/// SHUTDOWN_GRACE to exit before SIGKILL; the main loop powers off as soon
/// as they all have.
fn shut_down(reason: &str, ending: Ending) {
    // qarax-node presses the button again while it waits.
    if SHUTDOWN.set(ending).is_err() {
        return;
    }
    log(format!("{reason}, shutting down"));
    // -1 signals every process except init itself.
    let _ = kill(Pid::from_raw(-1), Signal::SIGTERM);
    thread::sleep(SHUTDOWN_GRACE);
    log(format!(
        "processes still running after {}s, killing them",
        SHUTDOWN_GRACE.as_secs()
    ));
    let _ = kill(Pid::from_raw(-1), Signal::SIGKILL);
    end_vm(ending);
}

fn end_vm(ending: Ending) -> ! {
    let (doing, command) = match ending {
        Ending::PowerOff => ("powering off", libc::RB_POWER_OFF),
        Ending::Reboot => ("rebooting", libc::RB_AUTOBOOT),
    };
    log(doing);
    unsafe {
        libc::sync();
        libc::reboot(command);
    }
    // reboot() only returns on failure. Exiting would panic the kernel; wait
    // for qarax-node to force the VM off instead.
    log(format!(
        "{doing} failed: {}",
        std::io::Error::last_os_error()
    ));
    loop {
        thread::park();
    }
}

/// The pid space is raised so that a process group's number, which the
/// agent signals its processes by, takes millions of new processes to come
/// back once the group is gone.
fn raise_pid_max() {
    // The kernel's limit on 64-bit targets.
    if let Err(e) = std::fs::write("/proc/sys/kernel/pid_max", "4194304") {
        log(format!("warning: raising pid_max: {e}"));
    }
}

/// Let users other than root bind ports below 1024 and ping, as container
/// runtimes do: images whose user isn't root count on it.
fn open_network_to_users() {
    for (sysctl, value) in [
        ("ip_unprivileged_port_start", "0"),
        ("ping_group_range", "0 2147483647"),
    ] {
        if let Err(e) = std::fs::write(format!("/proc/sys/net/ipv4/{sysctl}"), value) {
            log(format!("warning: setting {sysctl}: {e}"));
        }
    }
}

/// Where the kernel shows what it made of the VM's `ip=` parameters, in
/// resolv.conf's syntax: a `nameserver` line for each DNS server.
const KERNEL_IP_CONFIG: &str = "/proc/net/pnp";

/// Point the guest's resolver at its network's DNS server, and make sure
/// localhost resolves. An image's /etc/resolv.conf and /etc/hosts are what its
/// build left there, since container runtimes replace both at run time: none
/// (alpine), empty ones (ubuntu), or a public resolver (python:*-slim), which
/// bypasses the network's server and the names only it knows.
fn configure_name_resolution() {
    // Scratch images have no /etc; a failure shows in the writes below.
    let _ = std::fs::create_dir_all("/etc");

    match std::fs::read_to_string(KERNEL_IP_CONFIG) {
        Ok(ip_config) => match resolv_conf(&ip_config) {
            Some(contents) => {
                if let Err(e) = replace_file(Path::new("/etc/resolv.conf"), &contents) {
                    log(format!("warning: writing /etc/resolv.conf: {e}"));
                }
            }
            // A VM without a managed network has no ip= parameters, so no
            // DNS server of its network to name.
            None => {
                log("no DNS server in the ip= parameters; keeping the image's /etc/resolv.conf")
            }
        },
        Err(e) => log(format!("warning: reading {KERNEL_IP_CONFIG}: {e}")),
    }

    let hosts = Path::new("/etc/hosts");
    let current = match std::fs::read_to_string(hosts) {
        Ok(current) => current,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            log(format!("warning: reading /etc/hosts: {e}"));
            return;
        }
    };
    if let Some(contents) = hosts_with_localhost(&current)
        && let Err(e) = replace_file(hosts, &contents)
    {
        log(format!("warning: writing /etc/hosts: {e}"));
    }
}

/// The /etc/resolv.conf naming the DNS servers in `ip_config` (what
/// KERNEL_IP_CONFIG says), or None when it names none.
fn resolv_conf(ip_config: &str) -> Option<String> {
    let nameservers: String = ip_config
        .lines()
        .filter(|line| line.starts_with("nameserver "))
        .map(|line| format!("{line}\n"))
        .collect();
    (!nameservers.is_empty()).then(|| {
        format!(
            "# The DNS servers of this VM's network, from its ip= kernel parameters.\n{nameservers}"
        )
    })
}

/// `hosts` with localhost added, or None when it names localhost already.
/// The rest is kept: a VM with a persistent root disk can have entries of its
/// own there. IPv4 only: the guest kernel has no IPv6, so a ::1 entry would
/// hand programs that use localhost's first address one they can't use.
fn hosts_with_localhost(hosts: &str) -> Option<String> {
    let names_localhost = hosts.lines().any(|line| {
        let entry = line.split_once('#').map_or(line, |(entry, _comment)| entry);
        entry
            .split_whitespace()
            .skip(1)
            .any(|name| name == "localhost")
    });
    if names_localhost {
        return None;
    }
    let mut hosts = hosts.to_string();
    if !hosts.is_empty() && !hosts.ends_with('\n') {
        hosts.push('\n');
    }
    hosts.push_str("127.0.0.1\tlocalhost\n");
    Some(hosts)
}

/// Replace `path` with a regular file holding `contents`. It is renamed into
/// place, so a symlink at `path` is replaced rather than followed: an image's
/// /etc/resolv.conf can link into /run, to a file that doesn't exist here.
fn replace_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut staged = path.as_os_str().to_owned();
    staged.push(".qarax-init");
    std::fs::write(&staged, contents)?;
    std::fs::rename(&staged, path)
}

/// Mount the tmpfs for the agent's processes' output, and return how much
/// output it may hold: an eighth of the guest's memory, up to
/// MAX_OUTPUT_SPACE. The tmpfs is a little larger, for the pages that the
/// logs' ends and their dropped starts leave part empty.
fn mount_output_space() -> u64 {
    // SAFETY: an all-zero sysinfo is valid, and sysinfo only fails on a bad
    // pointer.
    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    unsafe { libc::sysinfo(&mut info) };
    let memory = info.totalram as u64 * u64::from(info.mem_unit);
    let budget = (memory / 8).min(MAX_OUTPUT_SPACE);
    let size = budget + budget / 4 + (8 << 20);
    if let Err(e) = std::fs::create_dir_all(PROCESSES_DIR) {
        log(format!("warning: creating {PROCESSES_DIR}: {e}"));
    } else if let Err(e) = mount(
        Some("tmpfs"),
        PROCESSES_DIR,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some(format!("size={size},mode=0755").as_str()),
    ) {
        log(format!("warning: mounting a tmpfs on {PROCESSES_DIR}: {e}"));
    }
    budget
}

/// Reap every child: the entrypoint, the agent's processes and the
/// orphans the kernel hands to init. An exit is looked at before it is
/// reaped, and the agent's are reaped with its process table locked: one
/// of its processes is in the table by the time its exit is recorded, and
/// the agent starting a command, whose start can fail and be reaped inside
/// Command::spawn, never loses that child to this loop.
fn reap_children(entrypoint: Pid, processes: &Processes) -> ! {
    let mut entrypoint = Some(entrypoint);
    loop {
        match waitid(Id::All, WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT) {
            Ok(status) => {
                let Some(pid) = status.pid() else {
                    continue;
                };
                if Some(pid) != entrypoint {
                    processes.reap(pid);
                    continue;
                }
                entrypoint = None;
                if let Ok(status) = waitpid(pid, None)
                    && let Some((exit_code, _)) = processes::exit_status(status)
                    && SHUTDOWN.get().is_none()
                {
                    std::process::exit(exit_code);
                }
            }
            // Once shutting down, everything having exited means no need to
            // wait out the rest of the grace period.
            Err(nix::errno::Errno::ECHILD) => match SHUTDOWN.get() {
                Some(&ending) => end_vm(ending),
                None => std::process::exit(0),
            },
            Err(e) => {
                log(format!("waitid: {e}"));
                std::process::exit(1);
            }
        }
    }
}

/// Become the image's workload: run `argv` in `working_dir` as `user`.
/// Returns only when it can't, with why.
fn run_workload(argv: &[String], working_dir: &Path, user: &str) -> String {
    let user = match user::find(user) {
        Ok(user) => user,
        Err(e) => return e,
    };
    // The workload has to own its console to open it anew, as /dev/stdout.
    for stream in [
        std::io::stdin().as_fd(),
        std::io::stdout().as_fd(),
        std::io::stderr().as_fd(),
    ] {
        if let Err(e) = fchown(stream, Some(user.uid), None) {
            log(format!("warning: giving the workload its console: {e}"));
        }
    }
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(working_dir);
    user::run_as(&mut command, &user);
    command.exec().to_string()
}

/// Raise the agent's soft limit on open files, 1024 as the kernel starts it, to
/// its hard limit, 4096: it keeps a log open for each of the 1024 processes it
/// remembers, on top of its calls and connections. The processes it starts
/// inherit it; the workload, forked before, doesn't.
fn raise_open_files_limit() -> nix::Result<()> {
    let (_, hard) = getrlimit(Resource::RLIMIT_NOFILE)?;
    setrlimit(Resource::RLIMIT_NOFILE, hard, hard)
}

fn main() {
    if fork_point::run_as_helper() {
        fork_point::helper(std::env::args_os().skip(1).collect());
    }

    try_mount("proc", "/proc", MsFlags::empty(), None);
    try_mount("sysfs", "/sys", MsFlags::empty(), None);
    try_mount("devtmpfs", "/dev", MsFlags::empty(), None);

    let _ = std::os::unix::fs::symlink("/proc/self/fd", "/dev/fd");
    let _ = std::os::unix::fs::symlink("/proc/self/fd/0", "/dev/stdin");
    let _ = std::os::unix::fs::symlink("/proc/self/fd/1", "/dev/stdout");
    let _ = std::os::unix::fs::symlink("/proc/self/fd/2", "/dev/stderr");

    maybe_switch_root();
    mount_container_filesystems();
    setup_loopback();
    raise_pid_max();
    open_network_to_users();
    configure_name_resolution();
    if let Err(e) = fork_point::install_helper() {
        log(format!("warning: {e}"));
    }
    // Before the workload starts, which may go to its fork point at once.
    let fork_point_listener = fork_point::bind(Path::new(fork_point::SOCKET))
        .map_err(|e| log(format!("warning: {e}")))
        .ok();

    let config: Config = std::fs::read_to_string(CONFIG_PATH)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    // The kernel starts init with HOME=/, which is no one's. Unless the image
    // sets it, each process gets its user's.
    unsafe { std::env::remove_var("HOME") };
    for var in &config.env {
        if let Some((key, val)) = var.split_once('=') {
            unsafe { std::env::set_var(key, val) };
        }
    }
    if let Some(ca) = &config.trusted_ca {
        let (variables, problems) = trust::trust(ca, Path::new("/"), |name| std::env::var_os(name));
        for (key, val) in variables {
            unsafe { std::env::set_var(key, val) };
        }
        for problem in problems {
            log(format!("warning: {problem}"));
        }
    }

    let working_dir = PathBuf::from(config.working_dir.as_deref().unwrap_or("/"));
    // Made if missing, as container runtimes do.
    let _ = std::fs::create_dir_all(&working_dir);

    // An image that names no user runs as root.
    let user = config.user.unwrap_or_else(|| "0".to_string());
    let mut argv = config.entrypoint;
    argv.extend(config.cmd);
    if argv.is_empty() {
        argv.push("/bin/sh".to_string());
    }

    log(format!("starting: {}", argv.join(" ")));

    match unsafe { fork() } {
        Ok(ForkResult::Child) => {
            let err = run_workload(&argv, &working_dir, &user);
            log(format!("failed to exec '{}': {}", argv[0], err));
            std::process::exit(1);
        }
        Ok(ForkResult::Parent { child }) => {
            if let Err(e) = raise_open_files_limit() {
                log(format!("raising the limit on open files failed: {e}"));
            }
            let output_space = mount_output_space();
            // epoll and eventfd, which can't fail at boot but for a kernel
            // built without them.
            let processes = Processes::start(
                PathBuf::from(PROCESSES_DIR),
                output_space,
                working_dir,
                user,
            )
            .expect("starting the guest agent's processes");
            let fork_point = Arc::new(ForkPoint::default());
            if let Some(listener) = fork_point_listener {
                fork_point::serve(Arc::clone(&fork_point), listener);
            }
            agent::spawn_server(Arc::clone(&processes), fork_point);
            spawn_power_button_watchers();
            reap_children(child, &processes);
        }
        Err(e) => {
            log(format!("fork failed: {e}"));
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_interfaces_default_routes_are_kept_by_their_gateways() {
        let hex = |ip: Ipv4Addr| format!("{:08X}", u32::from_ne_bytes(ip.octets()));
        let gateway = Ipv4Addr::new(10, 97, 0, 1);
        let subnet = Ipv4Addr::new(10, 97, 0, 0);
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        let any = Ipv4Addr::UNSPECIFIED;
        let routes = [
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT"
                .to_string(),
            format!(
                "eth0\t{}\t{}\t0003\t0\t0\t0\t{}\t0\t0\t0",
                hex(any),
                hex(gateway),
                hex(any)
            ),
            format!(
                "eth0\t{}\t{}\t0001\t0\t0\t0\t{}\t0\t0\t0",
                hex(subnet),
                hex(any),
                hex(mask)
            ),
            format!(
                "eth1\t{}\t{}\t0003\t0\t0\t0\t{}\t0\t0\t0",
                hex(any),
                hex(Ipv4Addr::new(10, 98, 0, 1)),
                hex(any)
            ),
        ]
        .join("\n");
        assert_eq!(default_gateways(&routes, "eth0"), vec![gateway]);
        assert_eq!(default_gateways(&routes, "eth2"), Vec::<Ipv4Addr>::new());
    }

    #[test]
    fn resolv_conf_names_the_dns_servers_of_the_ip_parameters() {
        let conf = resolv_conf("#MANUAL\nnameserver 10.95.0.1\n").unwrap();
        assert_eq!(
            conf.lines()
                .filter(|line| !line.starts_with('#'))
                .collect::<Vec<_>>(),
            ["nameserver 10.95.0.1"]
        );
        // No ip= parameters: nothing to replace the image's file with.
        assert_eq!(resolv_conf("#MANUAL\n"), None);
    }

    #[test]
    fn localhost_is_added_to_hosts_that_dont_name_it_and_the_rest_kept() {
        assert_eq!(
            hosts_with_localhost("").as_deref(),
            Some("127.0.0.1\tlocalhost\n")
        );
        assert_eq!(
            hosts_with_localhost("10.0.0.5 db\n# 127.0.0.1 localhost").as_deref(),
            Some("10.0.0.5 db\n# 127.0.0.1 localhost\n127.0.0.1\tlocalhost\n")
        );
        assert_eq!(
            hosts_with_localhost("127.0.0.1\tlocalhost localhost.localdomain\n"),
            None
        );
    }

    #[test]
    fn replacing_a_dangling_symlink_writes_a_file_in_its_place() {
        let dir = crate::processes::tests::tempdir::Dir::new();
        let path = dir.path().join("resolv.conf");
        // Like an image's link into /run, which is empty at boot.
        std::os::unix::fs::symlink(dir.path().join("run/resolv.conf"), &path).unwrap();

        replace_file(&path, "nameserver 10.95.0.1\n").unwrap();

        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "nameserver 10.95.0.1\n"
        );
    }

    #[test]
    fn entropy_that_is_not_hex_is_refused() {
        for bad in ["abc", "zz", "+f"] {
            assert_eq!(decode_hex(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn cmdline_parses_erofs_root_and_optional_upper_device() {
        let cmdline = "console=ttyS0 root=/dev/vda rootfstype=erofs qarax.upper=/dev/vdb qarax.upper_fstype=ext4 net.ifnames=0";
        assert_eq!(
            parse_cmdline_value(cmdline, "root=").as_deref(),
            Some("/dev/vda")
        );
        assert_eq!(
            parse_cmdline_value(cmdline, "rootfstype=").as_deref(),
            Some("erofs")
        );
        assert_eq!(parse_cmdline_value(cmdline, "rootflags="), None);
        assert_eq!(
            parse_cmdline_value(cmdline, "qarax.upper=").as_deref(),
            Some("/dev/vdb")
        );
        assert_eq!(
            parse_cmdline_value(cmdline, "qarax.upper_fstype=").as_deref(),
            Some("ext4")
        );
    }
}
