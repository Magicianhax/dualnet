//! The same proxy in a terminal, without the window.

use std::collections::HashMap;
use std::process::ExitCode;
use std::thread::sleep;
use std::time::{Duration, Instant};

use dualnet::engine::{Engine, PORT};
use dualnet::links::State;
use dualnet::system;
use dualnet::view::{Row, View, rate};
use windows_sys::Win32::System::Console::{
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
    SetConsoleCtrlHandler, SetConsoleMode,
};

const USAGE: &str = "\
Use Ethernet and Wi-Fi at the same time.

dualnet-cli [--port N] [--no-sysproxy]   run until Ctrl+C
dualnet-cli off                          restore the Windows proxy setting after a crash
dualnet-cli setup                        keep Wi-Fi connected alongside Ethernet";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run { port: u16, system_proxy: bool },
    Off,
    Setup,
    Help,
    Version,
}

fn parse(arguments: impl Iterator<Item = String>) -> Result<Command, String> {
    let (mut port, mut system_proxy) = (PORT, true);
    let mut arguments = arguments;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "off" => return Ok(Command::Off),
            "setup" => return Ok(Command::Setup),
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--no-sysproxy" => system_proxy = false,
            "--port" => {
                let number = arguments.next().and_then(|n| n.parse().ok());
                port = number.ok_or("--port needs a number from 0 to 65535")?;
            }
            other => return Err(format!("unknown argument: {other}\n\n{USAGE}")),
        }
    }
    Ok(Command::Run { port, system_proxy })
}

fn main() -> ExitCode {
    let result = parse(std::env::args().skip(1)).and_then(|command| match command {
        Command::Off => system::restore_proxy().map_err(|e| e.to_string()),
        Command::Setup => system::keep_wifi_connected().map_err(|e| e.to_string()),
        Command::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Command::Version => {
            println!("dualnet {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Run { port, system_proxy } => run(port, system_proxy),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("dualnet: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Ctrl+C, Ctrl+Break, closing the terminal, signing out and shutting down.
unsafe extern "system" fn on_exit(_event: u32) -> i32 {
    let _ = system::restore_proxy();
    std::process::exit(0);
}

fn run(port: u16, system_proxy: bool) -> Result<(), String> {
    if system_proxy {
        unsafe { SetConsoleCtrlHandler(Some(on_exit), 1) };
    }
    unsafe {
        let output = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0;
        if GetConsoleMode(output, &mut mode) != 0 {
            SetConsoleMode(output, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
    }
    let mut engine = Engine::new(port, system_proxy).map_err(|e| e.to_string())?;
    engine.start().map_err(|e| match e.kind() {
        std::io::ErrorKind::AddrInUse => format!("port {port} is in use"),
        _ => e.to_string(),
    })?;
    let address = engine.address().expect("just started").to_string();
    let mut view = View::default();
    let mut last = Instant::now();
    loop {
        let links = engine.pool.links();
        let now = Instant::now();
        view.tick(&links, now - last);
        last = now;
        let busy = links.iter().map(|l| (l.name.clone(), l.active())).collect();
        print!("\x1b[H\x1b[2J{}", table(&address, &view, &busy));
        sleep(Duration::from_secs(1));
    }
}

fn table(address: &str, view: &View, busy: &HashMap<String, usize>) -> String {
    let width = view.rows.iter().map(|r| r.name.chars().count()).max();
    let width = width.unwrap_or(0).max(4);
    let line = |name: &str, ip: &str, state: &str, busy: &str, down: &str, up: &str| {
        format!("  {name:<width$}  {ip:<15}  {state:<8}  {busy:>5}  {down:>11}  {up:>11}\n")
    };
    let mut table = format!("dualnet  {address}\n\n");
    table += &line("LINK", "IP", "STATUS", "CONNS", "DOWN", "UP");
    for Row { name, ip, state, rates, .. } in &view.rows {
        let state = match state {
            State::Checking => "checking",
            State::Online => "online",
            State::Offline => "offline",
        };
        let busy = busy.get(name).copied().unwrap_or(0).to_string();
        table += &line(name, ip, state, &busy, &rate(rates.down), &rate(rates.up));
    }
    if view.rows.is_empty() {
        table += "  no internet connection found\n";
    } else if view.rows.len() > 1 {
        let (total, busy) = (view.total(), busy.values().sum::<usize>().to_string());
        table += "\n";
        table += &line("TOTAL", "", "", &busy, &rate(total.down), &rate(total.up));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;
    use dualnet::view::Rates;

    fn parsed(line: &str) -> Result<Command, String> {
        parse(line.split_whitespace().map(String::from))
    }

    #[test]
    fn reads_arguments() {
        let run = |port, system_proxy| Ok(Command::Run { port, system_proxy });
        assert_eq!(parsed(""), run(8080, true));
        assert_eq!(parsed("--port 9000 --no-sysproxy"), run(9000, false));
        assert_eq!(parsed("off"), Ok(Command::Off));
        assert_eq!(parsed("setup"), Ok(Command::Setup));
        for bad in ["--port", "--port x", "--port 70000", "nonsense"] {
            assert!(parsed(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn shows_each_link_and_the_total() {
        let row = |name: &str, down| Row {
            name: name.into(),
            ip: "192.0.2.1".into(),
            state: State::Online,
            slot: 0,
            rates: Rates { down, up: 0 },
        };
        let mut view = View::default();
        assert!(table("x", &view, &HashMap::new()).contains("no internet connection found"));
        view.rows = vec![row("Ethernet", 3 << 20), row("Wi-Fi", 1 << 20)];
        let busy = HashMap::from([("Ethernet".into(), 4), ("Wi-Fi".into(), 2)]);
        let table = table("127.0.0.1:8080", &view, &busy);
        assert!(table.contains("3.0 MB/s") && table.contains("1.0 MB/s"));
        let total = table.lines().last().unwrap();
        assert!(total.contains("TOTAL") && total.contains('6') && total.contains("4.0 MB/s"));
    }
}
