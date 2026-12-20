use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use framework_lib::chromium_ec::CrosEc;
use framework_lib::power::{get_thermal, FanSpeed, TempSensor, ThermalInfo};

use crate::fan_config::Strategy;
use crate::fan_control::FanController;
use log::{debug, error, info, warn};
use serde::Serialize;

const SOCK_PATH: &str = "/tmp/fw-fanctrl-rs.sock";
const SOCK_INFO_PATH: &str = "/tmp/fw-fanctrl-info.sock";

mod fan_config;
mod fan_control;

#[derive(Debug, Default)]
struct TempParsed {
    ambient: Option<u32>,
    charger: Option<u32>,
    apu: Option<u32>,
    cpu: Option<u32>,
    gpu_vr: Option<u32>,
    gpu_vram: Option<u32>,
    gpu_amb: Option<u32>,
    gpu_temp: Option<u32>,
    fan_speeds: Vec<u32>,
}

#[derive(Serialize)]
struct Status {
    strategy: String,
    speed: u8,
    paused: bool,
}

#[derive(Serialize)]
struct StrategyEntry {
    name: String,
    glyph: String,
    order: usize,
}

/// Hard safety limit for the APU temperature limit.
/// Any request above this value is refused and the failsafe kicks in.
const MAX_TEMP_LIMIT: u32 = 100;

/// Temperature restored by the failsafe.
/// Matches the max_temp of the default ("quiet") strategy.
const DEFAULT_MAX_TEMP: u32 = 85;

/// Sets the APU temperature limit by invoking the `ryzenadj` CLI directly.
///
/// Safety:
///  - temperatures above [`MAX_TEMP_LIMIT`] are refused
///  - if `ryzenadj` fails for any reason, [`fail_safe`] runs, which sets the
///    default temperature, enables automatic fan control and notifies
fn set_max_temp(temp: u32) {
    if temp > MAX_TEMP_LIMIT {
        error!(
            "Refusing to set max temp to {} C: above the {} C safety limit",
            temp, MAX_TEMP_LIMIT
        );

        fail_safe(
            &CrosEc::new(),
            &format!(
                "Max temp of {} C refused: above the {} C safety limit",
                temp, MAX_TEMP_LIMIT
            ),
        );
    }

    if let Err(reason) = try_apply_max_temp(temp) {
        fail_safe(
            &CrosEc::new(),
            &format!(
                "ryzenadj failed to set the max temp to {} C: {}",
                temp, reason
            ),
        );
    }

    info!("APU temperature limit set to {} C", temp);
}

/// Sets the max temp to the default. Used by [`fail_safe`].
fn set_default_max_temp() -> Result<(), String> {
    error!(
        "Failsafe: setting the max temp to the default ({} C)",
        DEFAULT_MAX_TEMP
    );

    try_apply_max_temp(DEFAULT_MAX_TEMP)
}

/// Runs `ryzenadj --tctl-temp=<temp>`; returns `Err` with the reason on any failure.
fn try_apply_max_temp(temp: u32) -> Result<(), String> {
    let output = Command::new("ryzenadj")
        .arg(format!("--tctl-temp={}", temp))
        .output()
        .map_err(|e| format!("failed to run ryzenadj: {}", e))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);

        Err(format!(
            "ryzenadj exited with {}: {}",
            output.status,
            stderr.trim()
        ))
    }
}

fn parse_thermal(thermal: &ThermalInfo) -> TempParsed {
    let mut out = TempParsed::default();

    for sensor in &thermal.sensors {
        let value = match sensor.temp {
            TempSensor::Ok(temp) => Some(temp as u32),
            TempSensor::NotPowered
            | TempSensor::NotPresent
            | TempSensor::Error
            | TempSensor::NotCalibrated => None,
        };

        let Some(value) = value else {
            continue;
        };

        let name = sensor.name.trim().to_ascii_lowercase();

        /*
         * Sensor names are platform-dependent. For example:
         *
         *   ambient_f75303@4d
         *   charger_f75303@4d
         *   apu_f75303@4d
         *   cpu@4c
         *   gpu_amb_f75303@4d
         *   gpu_vr_f75303@4d
         *   gpu_vram_f75303@4d
         *   gpu_amdr23m@40
         *
         * Match by semantic prefix instead of requiring an exact name.
         */

        if name.starts_with("gpu_vram") {
            out.gpu_vram = Some(value);
        } else if name.starts_with("gpu_amb") {
            out.gpu_amb = Some(value);
        } else if name.starts_with("gpu_vr") {
            out.gpu_vr = Some(value);
        } else if name.starts_with("gpu") {
            // Any other GPU sensor is treated as the main GPU temperature.
            out.gpu_temp = Some(value);
        } else if name.starts_with("cpu") {
            out.cpu = Some(value);
        } else if name.starts_with("apu") {
            out.apu = Some(value);
        } else if name.starts_with("ambient") {
            out.ambient = Some(value);
        } else if name.starts_with("charger") {
            out.charger = Some(value);
        }
    }

    for fan in &thermal.fans {
        match fan.speed {
            FanSpeed::Rpm(rpm) => out.fan_speeds.push(rpm as u32),
            FanSpeed::Stalled => out.fan_speeds.push(0xFFFE),
            FanSpeed::NotPresent => {}
        }
    }

    out
}

fn fail_safe(ec: &CrosEc, message: &str) -> ! {
    error!("CRITICAL: {}", message);

    // Never leave a stale or unsafe temperature limit behind: set the
    // default max temp.
    if let Err(e) = set_default_max_temp() {
        error!("CRITICAL: Failed to set the default max temp: {}", e);
    }

    if let Err(e) = ec.autofanctrl(None) {
        error!("CRITICAL: Failed to enable automatic fan control: {:?}", e);
    } else {
        error!("Automatic fan control enabled");
    }

    match UnixStream::connect(SOCK_INFO_PATH) {
        Ok(mut stream) => {
            let msg = format!("emergency {}\n", message);

            if let Err(e) = stream.write_all(msg.as_bytes()) {
                error!("Failed to send emergency notification: {}", e);
            }
        }
        Err(e) => {
            error!("Failed to connect to notification listener: {}", e);
        }
    }

    std::process::exit(1);
}

lazy_static::lazy_static! {
    static ref BROADCAST_LOCK: Mutex<()> = Mutex::new(());
}

fn run_daemon() -> std::io::Result<()> {
    if Path::new(SOCK_PATH).exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "daemon already running Socket already exists?",
        ));
    }

    if Path::new(SOCK_INFO_PATH).exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "daemon already running Socket already exists?",
        ));
    }

    let (status_tx, status_rx) = mpsc::channel::<Status>();
    let clients = Arc::new(Mutex::new(Vec::new()));

    let info_listener = UnixListener::bind(SOCK_INFO_PATH)?;
    fs::set_permissions(SOCK_INFO_PATH, fs::Permissions::from_mode(0o666))?;

    let clients_clone = Arc::clone(&clients);
    let client_connected = Arc::new(Mutex::new(false));
    let connected_clone = Arc::clone(&client_connected);

    thread::spawn(move || {
        for stream in info_listener.incoming() {
            match stream {
                Ok(stream) => {
                    let mut clients_lock = clients_clone.lock().unwrap();
                    clients_lock.push(stream);
                    *client_connected.lock().unwrap() = true;
                }
                Err(e) => error!("Failed to accept client: {}", e),
            }
        }
    });

    let clients_clone = Arc::clone(&clients);

    thread::spawn(move || {
        for status in status_rx {
            let msg = match serde_json::to_string(&status) {
                Ok(m) => m,
                Err(_) => continue,
            };

            let msg = format!("{msg}\n");

            let mut clients = clients_clone.lock().unwrap();
            clients.retain_mut(|client| client.write_all(msg.as_bytes()).is_ok());
        }
    });

    let listener = UnixListener::bind(SOCK_PATH)?;
    fs::set_permissions(SOCK_PATH, fs::Permissions::from_mode(0o666))?;

    let mut config = fan_config::load_or_create_config();
    let strategy_name = Arc::new(Mutex::new(config.default_strategy.clone()));

    let current_strategy = Arc::new(Mutex::new(Strategy {
        order: 0,
        fan_speed_update_frequency: 2.0,
        max_temp: 80,
        glyph: "test-pipe".to_string(),
        moving_average_interval: 30,
        speed_curve: vec![],
    }));

    {
        let name = strategy_name.lock().unwrap();
        let mut profile = current_strategy.lock().unwrap();

        *profile = config
            .strategies
            .get(&*name)
            .expect("Missing default")
            .clone();
    }

    let controller = {
        let profile = current_strategy.lock().unwrap();
        FanController::new(&profile)
    };

    let controller = Arc::new(Mutex::new(controller));
    let profile_fan_clone = Arc::clone(&current_strategy);
    let strategy_name_clone = Arc::clone(&strategy_name);
    let controller_clone = Arc::clone(&controller);

    let paused = Arc::new(Mutex::new(false));
    let paused_thread = paused.clone();

    let fan_speed_shared = Arc::new(Mutex::new(0u8));
    let fan_speed_thread = Arc::clone(&fan_speed_shared);

    let mut last_strategy = String::new();
    let mut last_speed = 0;
    let mut last_active = false;

    let status_tx_fan = status_tx.clone();
    let status_tx_profile = status_tx.clone();

    let ec = CrosEc::new();

    let fan_thread = thread::spawn(move || loop {
        {
            info!("checking changes");

            let name_lock = strategy_name_clone.lock().unwrap();
            let fan_speed = fan_speed_thread.lock().unwrap();
            let paused = paused_thread.lock().unwrap();

            if &last_strategy != &*name_lock
                || last_speed != *fan_speed
                || last_active != *paused
                || *connected_clone.lock().unwrap()
            {
                info!("changes detected writing to socket");

                *connected_clone.lock().unwrap() = false;

                let status = Status {
                    strategy: name_lock.to_string(),
                    speed: *fan_speed,
                    paused: *paused,
                };

                status_tx_fan.send(status).unwrap();

                last_strategy = name_lock.clone();
                last_speed = *fan_speed;
                last_active = *paused;
            }
        }

        let sleep_time;

        {
            let is_paused = paused_thread.lock().unwrap();

            if *is_paused {
                drop(is_paused);
                thread::park();
                continue;
            }
        }

        {
            let profile = profile_fan_clone.lock().unwrap();
            let name = strategy_name_clone.lock().unwrap();

            sleep_time = profile.fan_speed_update_frequency;

            debug!("Update freq: {}", profile.fan_speed_update_frequency);
            debug!("Strategy: {}", *name);

            let thermal = get_thermal(&ec);

            let parsed = match thermal {
                Ok(thermal) => parse_thermal(&thermal),
                Err(e) => {
                    fail_safe(&ec, &format!("Failed to read thermal information: {:?}", e));
                }
            };

            debug!("{:?}", parsed);

            /*
             * Use the hottest relevant processor temperature.
             *
             * Depending on the platform we may have:
             *
             *   cpu@4c
             *   apu_f75303@4d
             *
             * Either one can be absent, so compare only values that
             * actually exist.
             */
            let temperature = match (parsed.cpu, parsed.apu) {
                (Some(cpu), Some(apu)) => cpu.max(apu) as f32,
                (Some(cpu), None) => cpu as f32,
                (None, Some(apu)) => apu as f32,
                (None, None) => 0.0,
            };

            /*
             * If a discrete GPU temperature exists, include it as well.
             * This means the fan curve reacts to whichever processor is
             * currently hottest.
             */
            let temperature = parsed
                .gpu_temp
                .map(|gpu| temperature.max(gpu as f32))
                .unwrap_or(temperature);

            debug!("temp: {:?}", temperature);

            let fan_speed = {
                let mut ctrl = controller_clone.lock().unwrap();
                ctrl.update(temperature, &profile)
            };

            let fan_speed_full: u8 = fan_speed as u8;

            {
                let mut fan_speed_lock = fan_speed_thread.lock().unwrap();
                *fan_speed_lock = fan_speed_full;
            }

            debug!("Fan speed: {}", fan_speed_full);

            match ec.fan_set_duty(None, fan_speed_full as u32) {
                Ok(()) => {
                    debug!("Fan duty set to {}%", fan_speed_full)
                }
                Err(e) => {
                    fail_safe(&ec, &format!("Failed to set fan duty: {:?}", e));
                }
            }
        }

        thread::sleep(Duration::from_secs_f32(sleep_time));
    });

    loop {
        let paused_listener = paused.clone();

        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];

            if let Ok(n) = stream.read(&mut buf) {
                let received = String::from_utf8_lossy(&buf[..n]).to_string();
                let received_trimmed = received.trim();

                if let Some(name) = received_trimmed.strip_prefix("use ") {
                    let name = name.trim();

                    info!("received: {}", received_trimmed);

                    if config.strategies.contains_key(name) {
                        {
                            let mut name_lock = strategy_name.lock().unwrap();
                            *name_lock = name.to_string();
                        }

                        {
                            let mut profile = current_strategy.lock().unwrap();
                            *profile = config.strategies[name].clone();
                        }

                        // Apply the strategy's max temperature limit via ryzenadj.
                        // On failure this runs the failsafe and exits.
                        let max_temp = config.strategies[name].max_temp;

                        set_max_temp(max_temp);

                        info!("Switched to strategy: {}", name);

                        let msg = format!("Switched to strategy: {}", name);
                        let _ = stream.write_all(msg.as_bytes());

                        let name_lock = strategy_name.lock().unwrap();
                        let fan_speed = fan_speed_shared.lock().unwrap();
                        let paused = paused_listener.lock().unwrap();

                        info!("changes detected writing to socket");

                        let status = Status {
                            strategy: name_lock.to_string(),
                            speed: *fan_speed,
                            paused: *paused,
                        };

                        status_tx_profile.send(status).unwrap();
                    } else {
                        warn!("Unknown strategy: {}", name);

                        let msg = format!("Unknown strategy: {}", name);
                        let _ = stream.write_all(msg.as_bytes());
                    }
                } else if received_trimmed == "print" {
                    let name_lock = strategy_name.lock().unwrap();
                    let fan_speed = fan_speed_shared.lock().unwrap();
                    let paused = paused_listener.lock().unwrap();

                    let status = Status {
                        strategy: name_lock.to_string(),
                        speed: *fan_speed,
                        paused: *paused,
                    };

                    let msg = serde_json::to_string(&status).unwrap();
                    let _ = stream.write_all(msg.as_bytes());
                } else if let Some(arguments) = received_trimmed.strip_prefix("print ") {
                    let name_lock = strategy_name.lock().unwrap();
                    let fan_speed = fan_speed_shared.lock().unwrap();
                    let paused = paused_listener.lock().unwrap();

                    let status = Status {
                        strategy: name_lock.to_string(),
                        speed: *fan_speed,
                        paused: *paused,
                    };

                    let msg = if arguments.trim() == "json" {
                        serde_json::to_string(&status).unwrap()
                    } else {
                        format!(
                            "Strategy: {}\nSpeed: {}\nActive: {}",
                            status.strategy, status.speed, status.paused
                        )
                    };

                    let _ = stream.write_all(msg.as_bytes());
                } else if received_trimmed.starts_with("list") {
                    let fmt = if received_trimmed == "list" {
                        "human"
                    } else {
                        received_trimmed.strip_prefix("list ").unwrap_or("").trim()
                    };

                    let mut sorted_strategies: Vec<(&String, &Strategy)> =
                        config.strategies.iter().collect();

                    sorted_strategies.sort_by_key(|(_, strategy)| strategy.order);

                    let mut response;

                    if fmt == "json" {
                        let entries: Vec<StrategyEntry> = sorted_strategies
                            .iter()
                            .map(|(name, strategy)| StrategyEntry {
                                name: (*name).clone(),
                                glyph: strategy.glyph.clone(),
                                order: strategy.order,
                            })
                            .collect();

                        response =
                            serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
                    } else {
                        response = String::from("Available strategies:\n");

                        for (name, strategy) in sorted_strategies {
                            response.push_str(&format!("  {:<15} {}\n", name, strategy.glyph));
                        }
                    }

                    let _ = stream.write_all(response.as_bytes());
                } else if received_trimmed == "reset" {
                    {
                        let mut profile = current_strategy.lock().unwrap();

                        *profile = config.strategies[&config.default_strategy.clone()].clone();
                    }

                    // Apply the default strategy's max temperature limit via ryzenadj.
                    // On failure this runs the failsafe and exits.
                    let max_temp = config.strategies[&config.default_strategy].max_temp;

                    set_max_temp(max_temp);

                    let msg = format!(
                        "Strategy reset to default! Strategy in use: {}",
                        config.default_strategy
                    );

                    let _ = stream.write_all(msg.as_bytes());
                } else if received_trimmed == "pause" {
                    let ec = CrosEc::new();

                    if let Err(e) = ec.autofanctrl(None) {
                        fail_safe(
                            &ec,
                            &format!("Failed to enable automatic fan control: {:?}", e),
                        );
                    }

                    let mut pause = paused_listener.lock().unwrap();
                    *pause = true;

                    let _ = stream.write_all(b"Service paused!");
                } else if received_trimmed == "resume" {
                    let mut pause = paused_listener.lock().unwrap();

                    *pause = false;

                    fan_thread.thread().unpark();

                    let _ = stream.write_all(b"Service resumed!");
                } else if received_trimmed == "reload" {
                    config = fan_config::load_or_create_config();

                    let _ = stream.write_all(b"Config reloaded");
                } else {
                    let _ = stream.write_all(b"unknown or unfinished argument");
                }
            }
        }
    }
}

fn send_to_daemon(msg: String) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(SOCK_PATH)?;

    stream.write_all(msg.as_bytes())?;

    let mut buf = [0u8; 1024];
    let n = stream.read(&mut buf)?;

    Ok(String::from_utf8_lossy(&buf[..n]).to_string())
}

fn print_help() {
    println!(
        "Usage:
             run             Start the fan control daemon (requires root)
             use <strategy>  Switch to a fan strategy
             list [format]   List all available strategies and their glyphs (format can be json or human)
             print <format>  Show current strategy, fan speed, and status (format can be json or human)
             reset           Reset strategy to default
             max-temp <temp> Set the APU skin temperature limit in C (failsafe to default above 100 or on failure)
             pause           Pause fan control
             resume          Resume fan control
             reload          Reload config
             listen          Listen for changes like fan speed, strategy, paused
             help / --help   Show this help message"
    );
}

fn notify_desktop(title: &str, message: &str, urgency: &str) {
    match Command::new("notify-send")
        .args(["-u", urgency, title, message])
        .status()
    {
        Ok(status) if status.success() => {}

        Ok(status) => {
            error!("notify-send exited with status {}", status);
        }

        Err(e) => {
            error!("Failed to execute notify-send: {}", e);
        }
    }
}

fn listen_socket() -> std::io::Result<()> {
    let mut was_connected = false;

    loop {
        let mut stream = loop {
            match UnixStream::connect(SOCK_INFO_PATH) {
                Ok(stream) => {
                    info!("Connected to fw-fanctrl daemon");

                    if !was_connected {
                        notify_desktop("fw-fanctrl-rs", "Fan control service connected", "normal");
                    }

                    was_connected = true;

                    break stream;
                }

                Err(e) => {
                    if was_connected {
                        notify_desktop(
                            "fw-fanctrl-rs",
                            "Fan control service is unavailable",
                            "critical",
                        );

                        was_connected = false;
                    }

                    eprintln!("Socket unavailable ({}), retrying in 1 second...", e);

                    thread::sleep(Duration::from_secs(1));
                }
            }
        };

        let mut buffer = [0u8; 4096];

        loop {
            match stream.read(&mut buffer) {
                Ok(0) => {
                    warn!("Daemon info socket closed");

                    notify_desktop(
                        "fw-fanctrl-rs",
                        "Fan control service stopped unexpectedly",
                        "critical",
                    );

                    was_connected = false;
                    break;
                }

                Ok(n) => {
                    let msg = String::from_utf8_lossy(&buffer[..n]);

                    for line in msg.lines() {
                        let line = line.trim();

                        if line.is_empty() {
                            continue;
                        }

                        if let Some(message) = line.strip_prefix("emergency ") {
                            notify_desktop("fw-fanctrl-rs", message.trim(), "critical");
                        } else {
                            println!("{}", line);
                        }
                    }
                }

                Err(e) => {
                    warn!("Error reading daemon socket: {}, reconnecting...", e);

                    notify_desktop(
                        "fw-fanctrl-rs",
                        "Lost connection to fan control service",
                        "critical",
                    );

                    was_connected = false;
                    break;
                }
            }
        }

        thread::sleep(Duration::from_secs(1));
    }
}

fn main() {
    env_logger::init();

    let args: Vec<String> = std::env::args().collect();

    if args.len() <= 1 || args.iter().any(|a| a == "--help" || a == "help") {
        print_help();
    } else if args.len() > 1 && args[1] == "run" {
        if unsafe { libc::geteuid() != 0 } {
            error!("Root privileges required.");
            std::process::exit(1);
        }

        if let Err(e) = run_daemon() {
            error!("failed: {}", e);
        }
    } else if args.len() > 1 && args[1] == "listen" {
        if let Err(e) = listen_socket() {
            error!("listen failed: {}", e);
        }
    } else if args[1] == "max-temp" {
        if args.len() < 3 {
            eprintln!("Usage: fw-fanctrl-rs max-temp <temperature in C>");
            std::process::exit(1);
        }

        match args[2].parse::<u32>() {
            Ok(temp) => {
                // On failure this runs the failsafe and exits.
                set_max_temp(temp);
            }
            Err(_) => {
                error!(
                    "Invalid temperature: '{}' (expected a number in C)",
                    args[2]
                );
                std::process::exit(1);
            }
        }
    } else if args.len() > 1 {
        let msg = args[1..].join(" ");

        match send_to_daemon(msg) {
            Ok(response) => println!("{}", response),
            Err(e) => error!("failed: {}", e),
        }
    }
}
