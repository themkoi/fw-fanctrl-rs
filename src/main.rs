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

use crate::fan_config::Strategy;
use crate::fan_control::FanController;
use log::{debug, error, info, warn};
use serde::Serialize;

const SOCK_PATH: &str = "/tmp/fw-fanctrl-rs.sock";
const SOCK_INFO_PATH: &str = "/tmp/fw-fanctrl-info.sock";

mod fan_config;
mod fan_control;

#[derive(Debug)]
struct TempParsed {
    f75303_local: Option<u32>,
    f75303_cpu: Option<u32>,
    f75303_ddr: Option<u32>,
    apu: Option<u32>,
    dgpu_vr: Option<u32>,
    dgpu_vram: Option<u32>,
    dgpu_amb: Option<u32>,
    dgpu_temp: Option<u32>,
    fan_speeds: Vec<u32>,
}

#[derive(Serialize)]
struct Status {
    strategy: String,
    speed: u8,
    paused: bool,
}

// Updated struct for serializing list output to JSON with order
#[derive(Serialize)]
struct StrategyEntry {
    name: String,
    glyph: String,
    order: usize,
}

fn parse_temp(input: &str) -> TempParsed {
    let mut out = TempParsed {
        f75303_local: None,
        f75303_cpu: None,
        f75303_ddr: None,
        apu: None,
        dgpu_vr: None,
        dgpu_vram: None,
        dgpu_amb: None,
        dgpu_temp: None,
        fan_speeds: Vec::new(),
    };

    for line in input.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let to_val = |s: &str| s.parse::<u32>().ok();

        if let Some(v) = line.strip_prefix("F75303_Local:") {
            out.f75303_local = to_val(v.split_whitespace().next().unwrap_or(""));
        } else if let Some(v) = line.strip_prefix("F75303_CPU:") {
            out.f75303_cpu = to_val(v.split_whitespace().next().unwrap_or(""));
        } else if let Some(v) = line.strip_prefix("F75303_DDR:") {
            out.f75303_ddr = to_val(v.split_whitespace().next().unwrap_or(""));
        } else if let Some(v) = line.strip_prefix("APU:") {
            out.apu = to_val(v.split_whitespace().next().unwrap_or(""));
        } else if let Some(v) = line.strip_prefix("dGPU VR:") {
            out.dgpu_vr = to_val(v.split_whitespace().next().unwrap_or(""));
        } else if let Some(v) = line.strip_prefix("dGPU VRAM:") {
            out.dgpu_vram = to_val(v.split_whitespace().next().unwrap_or(""));
        } else if let Some(v) = line.strip_prefix("dGPU AMB:") {
            out.dgpu_amb = to_val(v.split_whitespace().next().unwrap_or(""));
        } else if let Some(v) = line.strip_prefix("dGPU temp:") {
            out.dgpu_temp = v.contains("NotPowered").then(|| 0).or_else(|| to_val(v));
        } else if let Some(v) = line.strip_prefix("Fan Speed:") {
            if let Some(num) = to_val(v.split_whitespace().next().unwrap_or("")) {
                out.fan_speeds.push(num);
            }
        }
    }

    out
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
                Err(e) => eprintln!("Failed to accept client: {}", e),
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
        let profile = current_strategy.lock().unwrap(); // lock temporarily
        FanController::new(&profile) // use profile
    }; // lock is automatically dropped here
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
                    strategy: (name_lock).to_string(),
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

            let temp = Command::new("framework_tool").arg("--thermal").output();

            let temp = match temp {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("Failed to run framework_tool: {e}");
                    return;
                }
            };

            let stdout = String::from_utf8_lossy(&temp.stdout);
            let parsed = parse_temp(&stdout);
            debug!("{:?}", parsed);
            let temperature: f32;
            if parsed.apu > parsed.dgpu_temp {
                temperature = parsed.apu.map(|v| v as f32).unwrap_or(0.0);
            } else {
                temperature = parsed.dgpu_temp.map(|v| v as f32).unwrap_or(0.0);
            }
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
            let output = match Command::new("framework_tool")
                .arg("--fansetduty")
                .arg(fan_speed_full.to_string())
                .output()
            {
                Ok(out) => out,
                Err(e) => {
                    eprintln!("Failed to run framework_tool: {e}");
                    return;
                }
            };
            let stderr = str::from_utf8(&output.stderr).unwrap_or("<invalid utf8>");
            debug!("stderr: {}", stderr);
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

                        info!("Switched to strategy: {}", name);
                        let msg = format!("Switched to strategy: {}", name);
                        let _ = stream.write_all(msg.as_bytes());

                        let name_lock = strategy_name.lock().unwrap();
                        let fan_speed = fan_speed_shared.lock().unwrap();
                        let paused = paused_listener.lock().unwrap();

                        info!("changes detected writing to socket");
                        let status = Status {
                            strategy: (name_lock).to_string(),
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
                        strategy: (name_lock).to_string(),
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
                        strategy: (name_lock).to_string(),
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

                    // Collect and sort strategies by their order field
                    let mut sorted_strategies: Vec<(&String, &Strategy)> = config.strategies.iter().collect();
                    sorted_strategies.sort_by_key(|(_, strategy)| strategy.order);

                    let mut response = String::new();
                    if fmt == "json" {
                        let entries: Vec<StrategyEntry> = sorted_strategies
                            .iter()
                            .map(|(name, strategy)| StrategyEntry {
                                name: (*name).clone(),
                                glyph: strategy.glyph.clone(),
                                order: strategy.order,
                            })
                            .collect();
                        response = serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
                    } else {
                        // Default human-readable format
                        response = String::from("Available strategies:\n");
                        for (name, strategy) in sorted_strategies {
                            response.push_str(&format!("  {:<15} {}\n", name, strategy.glyph));
                        }
                    }
                    let _ = stream.write_all(response.as_bytes());
                } else if let Some(arguments) = received_trimmed.strip_prefix("tool ") {
                    let mut cmd = Command::new("framework_tool");
                    for arg in arguments.split_whitespace() {
                        cmd.arg(arg);
                    }
                    let output = cmd.output().expect("framework_tool failed");
                    let stderr = std::str::from_utf8(&output.stderr).unwrap_or("<invalid utf8>");
                    let _ = stream.write_all(stderr.as_bytes());
                } else if received_trimmed == "reset" {
                    let mut profile = current_strategy.lock().unwrap();
                    *profile = config.strategies[&config.default_strategy.clone()].clone();
                    let msg = format!(
                        "Strategy reset to default! Strategy in use: {}",
                        config.default_strategy
                    );
                    let _ = stream.write_all(msg.as_bytes());
                } else if received_trimmed == "pause" {
                    Command::new("framework_tool")
                        .arg("--autofanctrl")
                        .output()
                        .expect("framework_tool failed");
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
             pause           Pause fan control
             resume          Resume fan control
             reload          Reload config
             listen          Listen for changes like fan speed, strategy, paused
             tool <args>     Run arbitrary framework_tool commands
             help / --help   Show this help message"
    );
}

fn listen_socket() -> std::io::Result<()> {
    let mut stream = loop {
        match UnixStream::connect(SOCK_INFO_PATH) {
            Ok(s) => break s,
            Err(e) => {
                eprintln!("Socket not available yet ({}), retrying in 1 second...", e);
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    };

    let mut buffer = [0u8; 1024];

    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                let msg = String::from_utf8_lossy(&buffer[..n]).trim().to_string();
                if !msg.is_empty() {
                    println!("{}", msg);
                }
            }
            Err(e) => {
                eprintln!("Read error: {}", e);
                break;
            }
        }
    }

    Ok(())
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
        listen_socket().unwrap();
    } else if args.len() > 1 {
        let msg = args[1..].join(" ");
        match send_to_daemon(msg) {
            Ok(response) => println!("{}", response),
            Err(e) => error!("failed: {}", e),
        }
    }
}