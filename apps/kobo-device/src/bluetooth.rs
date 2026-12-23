//! Bluetooth adapter control through the Kobo firmware's BlueZ service.

use crate::{process::kill_group, radio};
use std::fs;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

static CONTROLLER: Mutex<()> = Mutex::new(());
static SLEEPING: AtomicBool = AtomicBool::new(false);

const COMMAND: &str = "bluetoothctl";
const TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const INFO_TIMEOUT: Duration = Duration::from_secs(1);
const SCAN_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub available: bool,
    pub powered: bool,
    pub devices: Vec<Device>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    pub address: String,
    pub name: String,
    pub connected: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Status,
    Power(bool),
    Scan,
    Connect(String),
}

pub fn request(request: Request) -> io::Result<Status> {
    check_cancelled(true)?;
    let radio = radio::lock();
    let _controller = CONTROLLER.lock().unwrap_or_else(PoisonError::into_inner);
    check_cancelled(true)?;

    let result = match request {
        Request::Status => {
            drop(radio);
            status(true)
        }
        Request::Power(enabled) => {
            if enabled {
                power_on(true)?;
            } else {
                let _ = run_with_timeout(&["power", "off"], TIMEOUT, true)?;
            }
            if !enabled
                && let Some(helper) = std::env::var_os("BOKHEIM_KOBO_WIFI_HELPER")
                && !wifi_enabled()?
            {
                run_external(Command::new("/bin/sh").arg(helper).arg("off"), Duration::from_secs(15), "power down unused Wi-Fi/Bluetooth radio", true)?;
                crate::wifi::radio_changed();
            }
            drop(radio);
            status(true)
        }
        Request::Scan => {
            drop(radio);
            scan(true)
        }
        Request::Connect(address) => {
            ensure_controller(true)?;
            if !controller_power_with(|args| run_with_timeout(args, TIMEOUT, true))? {
                power_on(true)?;
            }
            // Keep power transitions serialized, but let Wi-Fi operations and
            // sleep preparation proceed while BlueZ connects or lists devices.
            drop(radio);
            let _ = run_with_timeout(&["connect", &address], CONNECT_TIMEOUT, true)?;
            status(true)
        }
    };
    check_cancelled(true)?;
    result
}

/// Owned by the serialized radio worker across the entire logical sleep.
pub(crate) struct SleepGuard {
    restore_power: bool,
}

fn sleep_controller(powered: bool, mut set_power: impl FnMut(bool) -> io::Result<()>) -> io::Result<bool> {
    if powered {
        if let Err(error) = set_power(false) {
            // A failed command may still have changed the adapter.
            if let Err(restore) = set_power(true) {
                eprintln!("Kobo Bluetooth rollback failed: {restore}");
            }
            return Err(error);
        }
    }
    Ok(powered)
}

fn controller_power_with(mut command: impl FnMut(&[&str]) -> io::Result<Vec<u8>>) -> io::Result<bool> {
    let powered = |output: &[u8]| {
        String::from_utf8_lossy(output).lines().find_map(|line| match line.trim() {
            "Powered: yes" => Some(true),
            "Powered: no" => Some(false),
            _ => None,
        })
    };
    if let Ok(output) = command(&["show"])
        && let Some(power) = powered(&output)
    {
        return Ok(power);
    }
    // Some firmware intermittently rejects the default-controller form.
    let controllers = command(&["list"])?;
    let text = String::from_utf8_lossy(&controllers);
    let address = text.lines().find_map(controller_address).ok_or_else(|| io::Error::other("Bluetooth controller power state is unavailable"))?;
    powered(&command(&["show", &address])?).ok_or_else(|| io::Error::other("Bluetooth controller returned no power state"))
}

impl SleepGuard {
    pub(crate) fn prepare() -> io::Result<Self> {
        let _controller = CONTROLLER.lock().unwrap_or_else(PoisonError::into_inner);
        if SLEEPING.swap(true, Ordering::AcqRel) {
            return Err(io::Error::other("Bluetooth sleep is already active"));
        }
        let result = (|| {
            if !Path::new("/sys/class/bluetooth/hci0").exists() {
                return Ok(false);
            }
            let powered = controller_power_with(run)?;
            sleep_controller(powered, |enabled| run(&["power", if enabled { "on" } else { "off" }]).map(|_| ()))
        })();
        match result {
            Ok(restore_power) => Ok(Self { restore_power }),
            Err(error) => {
                SLEEPING.store(false, Ordering::Release);
                Err(error)
            }
        }
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        let _controller = CONTROLLER.lock().unwrap_or_else(PoisonError::into_inner);
        if self.restore_power {
            // Wi-Fi has already finished restoring shared hardware on this worker.
            if let Err(error) = power_on(false) {
                eprintln!("Kobo Bluetooth recovery failed: {error}");
            }
        }
        SLEEPING.store(false, Ordering::Release);
    }
}

fn status(cancellable: bool) -> io::Result<Status> {
    check_cancelled(cancellable)?;
    // A supported, stopped controller must still have an enabled power switch.
    // bluetoothctl can wait indefinitely when BlueZ has not been started.
    if !Path::new("/sys/class/bluetooth/hci0").exists() && hardware_present() {
        return Ok(Status { available: true, powered: false, devices: Vec::new() });
    }
    let run = |arguments: &[&str]| run_with_timeout(arguments, TIMEOUT, cancellable);
    // Some Kobo BlueZ versions intermittently return a non-zero status for
    // `show` even though the controller is present. `list` is a reliable
    // controller-presence probe, so use it as a fallback instead of turning a
    // transient bluetoothctl failure into "Bluetooth unavailable".
    let (powered, available) = match run(&["show"]) {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output);
            (text.lines().any(|line| line.trim() == "Powered: yes"), text.lines().any(|line| line.starts_with("Controller ")))
        }
        Err(show_error) => {
            check_cancelled(cancellable)?;
            let controllers = run(&["list"]);
            match controllers {
                Ok(output) => {
                    let text = String::from_utf8_lossy(&output);
                    let Some(controller) = text.lines().find_map(controller_address) else {
                        return Ok(Status { available: hardware_present(), powered: false, devices: Vec::new() });
                    };
                    match run(&["show", &controller]) {
                        Ok(output) => {
                            let text = String::from_utf8_lossy(&output);
                            (text.lines().any(|line| line.trim() == "Powered: yes"), true)
                        }
                        Err(_) => (false, true),
                    }
                }
                Err(_) if hardware_present() => {
                    return Ok(Status { available: true, powered: false, devices: Vec::new() });
                }
                Err(_) => return Err(show_error),
            }
        }
    };
    if !available {
        return Ok(Status { available: hardware_present(), powered: false, devices: Vec::new() });
    }
    // BlueZ keeps known/paired devices in its controller cache. Read that
    // cache even while the adapter is powered off so previously connected
    // devices remain remembered and visible after an app restart.
    let devices = list_devices(cancellable)?;
    check_cancelled(cancellable)?;
    Ok(Status { available: true, powered, devices })
}

const ATTACH_LOG: &str = "/tmp/bokheim-rtk-hciattach.log";

/// Supported hardware remains available while its services are stopped.
pub fn available() -> bool {
    Path::new("/sys/class/bluetooth/hci0").exists() || hardware_present()
}

fn hardware_present() -> bool {
    cfg!(target_arch = "arm") && Path::new("/sbin/rtk_hciattach").is_file() && Path::new("/dev/ttymxc1").exists()
}

/// Called while the shared radio lock is held, before Wi-Fi powers it down.
pub(crate) fn powered() -> io::Result<bool> {
    if !Path::new("/sys/class/bluetooth/hci0").exists() {
        return Ok(false);
    }
    controller_power_with(run)
}

fn wifi_enabled() -> io::Result<bool> {
    let interface = std::env::var_os("INTERFACE").ok_or_else(|| io::Error::other("Wi-Fi interface is missing while checking shared radio power"))?;
    match fs::read_to_string(Path::new("/sys/class/net").join(interface).join("flags")) {
        Ok(flags) => Ok(u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).map_err(io::Error::other)? & libc::IFF_UP as u32 != 0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn power_on(cancellable: bool) -> io::Result<()> {
    ensure_controller(cancellable)?;
    match run_with_timeout(&["power", "on"], TIMEOUT, cancellable) {
        Ok(_) => Ok(()),
        Err(error) if hardware_present() => {
            check_cancelled(cancellable)?;
            if controller_power_with(|arguments| run_with_timeout(arguments, TIMEOUT, cancellable)).unwrap_or(false) {
                return Ok(());
            }
            check_cancelled(cancellable)?;
            eprintln!("Kobo Bluetooth power-on failed; restarting UART controller: {error}");
            // A UART controller can remain registered after the chip loses
            // power. Retrying BlueZ alone cannot restore its firmware link.
            for entry in fs::read_dir("/proc")? {
                let entry = entry?;
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<libc::pid_t>() else { continue };
                let Ok(command) = fs::read(entry.path().join("cmdline")) else { continue };
                let mut arguments = command.split(|byte| *byte == 0);
                let program = arguments.next().unwrap_or_default();
                if program.rsplit(|byte| *byte == b'/').next() == Some(b"rtk_hciattach".as_slice()) && arguments.any(|argument| argument == b"ttymxc1" || argument == b"/dev/ttymxc1") {
                    check_cancelled(cancellable)?;
                    if unsafe { libc::kill(pid, libc::SIGTERM) } < 0 {
                        let error = io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::ESRCH) {
                            return Err(error);
                        }
                    }
                }
            }
            let deadline = Instant::now() + TIMEOUT;
            while Path::new("/sys/class/bluetooth/hci0").exists() {
                check_cancelled(cancellable)?;
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Stale Bluetooth controller did not detach"));
                }
                thread::sleep(Duration::from_millis(100));
            }
            ensure_controller(cancellable)?;
            run_with_timeout(&["power", "on"], TIMEOUT, cancellable).map(|_| ())
        }
        Err(error) => Err(error),
    }
}

fn ensure_controller(cancellable: bool) -> io::Result<()> {
    check_cancelled(cancellable)?;
    if !available() {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "Bluetooth hardware is unavailable"));
    }
    start_service("org.bluez", cancellable)?;
    if Path::new("/sys/class/bluetooth/hci0").exists() {
        return start_service("org.bluealsa", cancellable);
    }

    // The UART needs its own power module. Cycling Wi-Fi does not power
    // Bluetooth and can disconnect active synchronization and SSH sessions.
    let module = {
        let mut modules = Vec::new();
        for platform in fs::read_dir("/drivers")? {
            let platform = platform?.path();
            for path in [platform.join("wifi/sdio_bt_pwr.ko"), platform.join("sdio_bt_pwr.ko")] {
                if path.is_file() {
                    modules.push(path);
                }
            }
        }
        if modules.len() != 1 {
            return Err(io::Error::other("Could not identify a unique Bluetooth power module"));
        }
        modules.remove(0)
    };
    if !Path::new("/sys/module/sdio_bt_pwr").exists() {
        run_external(Command::new("/sbin/insmod").arg(&module), TIMEOUT, "take control of Bluetooth power", cancellable)?;
    }
    // Firmware can leave a powered chip at its negotiated UART speed after
    // detaching hci0. Force a cold start before the 115200-baud handshake.
    run_external(Command::new("/sbin/rmmod").arg("sdio_bt_pwr"), TIMEOUT, "reset Bluetooth power", cancellable)?;
    thread::sleep(Duration::from_secs(1));
    run_external(Command::new("/sbin/insmod").arg(&module), TIMEOUT, "power Bluetooth controller", cancellable)?;
    thread::sleep(Duration::from_secs(1));

    let result = attach_controller(cancellable);
    if result.is_err() {
        if let Err(error) = run_external(Command::new("/sbin/rmmod").arg("sdio_bt_pwr"), Duration::from_secs(5), "release Bluetooth power after failed startup", false) {
            eprintln!("Kobo Bluetooth power rollback failed: {error}");
        }
    }
    result
}

fn attach_controller(cancellable: bool) -> io::Result<()> {
    check_cancelled(cancellable)?;
    // The attach process lives as long as Bluetooth, so its output must not
    // hold a file open on the onboard partition while it is shared over USB.
    let output = fs::File::create(ATTACH_LOG)?;
    let mut attach = Command::new("/sbin/rtk_hciattach")
        .args(["-n", "-s", "115200", "/dev/ttymxc1", "rtk_h5"])
        .process_group(0)
        .env_remove("LD_LIBRARY_PATH")
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output)
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("Could not initialize Bluetooth controller: {error}")))?;
    let started = Instant::now();
    let failed = |attach: &mut std::process::Child, error: io::Error| {
        kill_group(attach);
        eprintln!("rtk_hciattach failed after {} ms: {error}\n{}", started.elapsed().as_millis(), fs::read_to_string(ATTACH_LOG).unwrap_or_default());
        error
    };

    // rtk_hciattach loads the controller firmware over the 115200 baud UART
    // before hci0 appears, which takes several seconds on a cold radio.
    for _ in 0..150 {
        if let Err(error) = check_cancelled(cancellable) {
            kill_group(&mut attach);
            return Err(error);
        }
        if Path::new("/sys/class/bluetooth/hci0").exists() {
            eprintln!("Bluetooth controller attached after {} ms", started.elapsed().as_millis());
            if let Err(error) = run_external(Command::new("/bin/hciconfig").arg("hci0").arg("up"), Duration::from_secs(3), "bring Bluetooth controller up", cancellable) {
                return Err(failed(&mut attach, error));
            }
            if let Err(error) = start_service("org.bluealsa", cancellable) {
                return Err(failed(&mut attach, error));
            }
            let deadline = Instant::now() + TIMEOUT;
            loop {
                if let Err(error) = check_cancelled(cancellable) {
                    return Err(failed(&mut attach, error));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(failed(&mut attach, io::Error::new(io::ErrorKind::TimedOut, "Bluetooth service did not register the controller")));
                }
                if let Ok(output) = run_with_timeout(&["list"], remaining.min(Duration::from_secs(1)), cancellable)
                    && String::from_utf8_lossy(&output).lines().any(|line| controller_address(line).is_some())
                {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            return Ok(());
        }
        match attach.try_wait() {
            Ok(None) => {}
            result => {
                let error = result.err().unwrap_or_else(|| io::Error::other("Bluetooth controller initialization failed; see rtk_hciattach"));
                return Err(failed(&mut attach, error));
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(failed(&mut attach, io::Error::new(io::ErrorKind::TimedOut, "Bluetooth controller initialization timed out")))
}

fn start_service(name: &str, cancellable: bool) -> io::Result<()> {
    run_external(
        Command::new("/bin/dbus-send").args(["--system", "--print-reply", "--reply-timeout=5000", "--dest=org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus.StartServiceByName", &format!("string:{name}"), "uint32:0"]),
        Duration::from_secs(6),
        &format!("start Bluetooth service {name}"),
        cancellable,
    )
}

fn scan(cancellable: bool) -> io::Result<Status> {
    let current = status(cancellable)?;
    if !current.available {
        return Ok(current);
    }
    if !current.powered {
        return Ok(current);
    }

    // bluetoothctl keeps the scan command open while discovery is active.
    // Its own timeout lets the command finish cleanly, after which the
    // adapter's device cache can be read with `devices`.
    let _ = run_with_timeout(&["--timeout", "8", "scan", "on"], SCAN_TIMEOUT, cancellable)?;
    status(cancellable)
}

fn list_devices(cancellable: bool) -> io::Result<Vec<Device>> {
    let output = run_with_timeout(&["devices"], TIMEOUT, cancellable)?;
    let mut devices = parse_devices(&String::from_utf8_lossy(&output));
    for device in &mut devices {
        check_cancelled(cancellable)?;
        // This firmware's bluetoothctl does not support the newer
        // `devices Connected` filter and returns "Too many arguments".
        // Query each known device through the BlueZ Device API exposed by
        // `info`, which also works for devices paired before Bokheim started.
        device.connected = run_with_timeout(&["info", &device.address], INFO_TIMEOUT, cancellable).ok().map(|output| String::from_utf8_lossy(&output).lines().any(|line| line.trim() == "Connected: yes")).unwrap_or(false);
    }
    devices.sort_by(|left, right| right.connected.cmp(&left.connected).then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase())).then_with(|| left.address.cmp(&right.address)));
    Ok(devices)
}

fn parse_devices(text: &str) -> Vec<Device> {
    let mut devices = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(device_marker) = fields.position(|field| field == "Device") else { continue };
        let Some(address) = fields.next() else { continue };
        if device_marker > 0 && device_marker != 1 {
            continue;
        }
        if !is_device_address(address) {
            continue;
        }
        let name = fields.collect::<Vec<_>>().join(" ");
        if name.is_empty() || is_device_address(&name) || name.eq_ignore_ascii_case("unknown device") {
            continue;
        }
        if devices.iter().any(|device: &Device| device.address.eq_ignore_ascii_case(address)) {
            continue;
        }
        devices.push(Device { address: address.to_owned(), name, connected: false });
    }
    devices
}

fn is_device_address(value: &str) -> bool {
    value.len() == 17 && value.split(':').count() == 6 && value.split(':').all(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn controller_address(line: &str) -> Option<String> {
    let mut fields = line.split_whitespace();
    (fields.next() == Some("Controller")).then(|| fields.next().filter(|address| is_device_address(address)).map(str::to_owned)).flatten()
}

fn run(arguments: &[&str]) -> io::Result<Vec<u8>> {
    run_with_timeout(arguments, TIMEOUT, false)
}

fn check_cancelled(cancellable: bool) -> io::Result<()> {
    if cancellable && (radio::sleep_requested() || SLEEPING.load(Ordering::Acquire)) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Bluetooth operation interrupted for sleep"));
    }
    Ok(())
}

fn run_external(command: &mut Command, timeout: Duration, operation: &str, cancellable: bool) -> io::Result<()> {
    check_cancelled(cancellable)?;
    let mut child = command.process_group(0).env_remove("LD_LIBRARY_PATH").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|error| io::Error::new(error.kind(), format!("Could not start {operation}: {error}")))?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Err(error) = check_cancelled(cancellable) {
            kill_group(&mut child);
            return Err(error);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                kill_group(&mut child);
                if status.success() {
                    return Ok(());
                }
                return Err(io::Error::other(format!("{operation} failed ({status})")));
            }
            Ok(None) => {}
            Err(error) => {
                kill_group(&mut child);
                return Err(error);
            }
        }
        if Instant::now() >= deadline {
            kill_group(&mut child);
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("{operation} timed out")));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn run_with_timeout(arguments: &[&str], timeout: Duration, cancellable: bool) -> io::Result<Vec<u8>> {
    check_cancelled(cancellable)?;
    let mut child = Command::new(COMMAND).args(arguments).process_group(0).env_remove("LD_LIBRARY_PATH").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|error| io::Error::new(error.kind(), format!("Bluetooth control unavailable: {error}")))?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Err(error) = check_cancelled(cancellable) {
            kill_group(&mut child);
            return Err(error);
        }
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                kill_group(&mut child);
                return Err(error);
            }
        };
        if let Some(status) = status {
            kill_group(&mut child);
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            child.stdout.take().map(|mut pipe| pipe.read_to_end(&mut stdout));
            child.stderr.take().map(|mut pipe| pipe.read_to_end(&mut stderr));
            if status.success() {
                return Ok(stdout);
            }
            // bluetoothctl commonly writes connection failures to stdout on
            // Kobo, while other BlueZ builds use stderr. Keep whichever
            // stream contains the diagnostic instead of reducing it to the
            // generic command name.
            let detail = {
                let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
                if stderr.is_empty() { String::from_utf8_lossy(&stdout).trim().to_owned() } else { stderr }
            };
            return Err(io::Error::other(if detail.is_empty() { format!("Bluetooth command failed: bluetoothctl {}", arguments.join(" ")) } else { detail }));
        }
        if Instant::now() >= deadline {
            kill_group(&mut child);
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("Bluetooth command timed out: bluetoothctl {}", arguments.join(" "))));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod sleep_tests {
    use super::*;

    #[test]
    fn sleep_uses_the_firmware_controller_fallback_and_rejects_unknown_power() {
        let mut calls = Vec::new();
        assert!(
            controller_power_with(|args| {
                calls.push(args.join(" "));
                match args {
                    ["show"] => Err(io::Error::other("transient firmware error")),
                    ["list"] => Ok(b"Controller AA:BB:CC:DD:EE:FF Kobo\n".to_vec()),
                    ["show", "AA:BB:CC:DD:EE:FF"] => Ok(b"Powered: yes\n".to_vec()),
                    _ => panic!("unexpected command"),
                }
            })
            .unwrap()
        );
        assert_eq!(calls, ["show", "list", "show AA:BB:CC:DD:EE:FF"]);
        assert!(controller_power_with(|_| Ok(Vec::new())).is_err());
    }

    #[test]
    fn sleep_preserves_an_off_adapter_and_rolls_back_partial_failure() {
        let mut changes = Vec::new();
        assert!(
            !sleep_controller(false, |power| {
                changes.push(power);
                Ok(())
            })
            .unwrap()
        );
        assert!(changes.is_empty());
        assert!(
            sleep_controller(true, |power| {
                changes.push(power);
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(changes, [false]);
        changes.clear();
        assert!(
            sleep_controller(true, |power| {
                changes.push(power);
                if power { Ok(()) } else { Err(io::Error::other("partial shutdown")) }
            })
            .is_err()
        );
        assert_eq!(changes, [false, true]);
    }
}
