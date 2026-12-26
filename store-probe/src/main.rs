//! Tries, from inside a Microsoft Store style package, each system change that
//! dualnet needs. Built and run on GitHub only: it edits the proxy setting.
//!
//!     dualnet-probe <report file> <action> [args]
//!
//! `breakaway <action>` runs the action in a child outside the package.

use std::io::Write as _;
use std::mem::{size_of, zeroed};
use std::net::TcpListener;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, GlobalFree, HANDLE};
use windows_sys::Win32::NetworkManagement::IpHelper::GetBestInterface;
use windows_sys::Win32::Networking::WinInet::*;
use windows_sys::Win32::Networking::WinSock as ws;
use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, REG_DWORD, RegSetKeyValueW};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::System::WindowsProgramming::PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_ENABLE_PROCESS_TREE;
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};

const POLICY_KEY: &str = r"SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy";
const POLICY_VALUE: &str = "fMinimizeConnections";

type Outcome = Result<String, String>;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let [report, action, rest @ ..] = args.as_slice() else {
        eprintln!("usage: dualnet-probe <report file> <action> [args]");
        process::exit(2);
    };
    let outcome = run(report, action, rest);
    let (word, text) = match &outcome {
        Ok(text) => ("ok", text),
        Err(text) => ("error", text),
    };
    let line = format!("{action} [{}] {word}: {text}\n", package_name());
    let written = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(report)
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = written {
        eprintln!("cannot write {report}: {e}");
        process::exit(3);
    }
    process::exit(i32::from(outcome.is_err()));
}

fn run(report: &str, action: &str, rest: &[String]) -> Outcome {
    let first = rest.first().map(String::as_str);
    match (action, first) {
        ("identity", _) => Ok(package_name()),
        ("set-proxy", Some(server)) => write_proxy(Some(server)).and_then(|()| read_proxy()),
        ("clear-proxy", _) => write_proxy(None).and_then(|()| read_proxy()),
        ("set-policy", _) => set_policy(),
        ("set-policy-elevated", _) => set_policy_elevated(),
        ("pin-socket", _) => pin_socket(),
        ("serve", Some(port)) => serve(port),
        ("breakaway", Some(_)) => breakaway(report, rest),
        _ => Err("unknown action".into()),
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn last_error(what: &str) -> String {
    format!("{what} failed, code {}", unsafe { GetLastError() })
}

fn package_name() -> String {
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    match unsafe { GetCurrentPackageFullName(&mut len, buf.as_mut_ptr()) } {
        0 => String::from_utf16_lossy(&buf[..len.saturating_sub(1) as usize]),
        _ => "not packaged".into(),
    }
}

// ── Windows proxy setting ───────────────────────────────────────────────────

fn option_list(options: &mut [INTERNET_PER_CONN_OPTIONW]) -> INTERNET_PER_CONN_OPTION_LISTW {
    INTERNET_PER_CONN_OPTION_LISTW {
        dwSize: size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
        pszConnection: null_mut(),
        dwOptionCount: options.len() as u32,
        dwOptionError: 0,
        pOptions: options.as_mut_ptr(),
    }
}

fn write_proxy(server: Option<&str>) -> Result<(), String> {
    let mut address = wide(server.unwrap_or(""));
    let flags = PROXY_TYPE_DIRECT | server.map_or(0, |_| PROXY_TYPE_PROXY);
    let mut options = [
        INTERNET_PER_CONN_OPTIONW {
            dwOption: INTERNET_PER_CONN_FLAGS,
            Value: INTERNET_PER_CONN_OPTIONW_0 { dwValue: flags },
        },
        INTERNET_PER_CONN_OPTIONW {
            dwOption: INTERNET_PER_CONN_PROXY_SERVER,
            Value: INTERNET_PER_CONN_OPTIONW_0 {
                pszValue: address.as_mut_ptr(),
            },
        },
    ];
    let list = option_list(&mut options);
    let done = unsafe {
        InternetSetOptionW(
            null(),
            INTERNET_OPTION_PER_CONNECTION_OPTION,
            (&raw const list).cast(),
            list.dwSize,
        )
    };
    if done == 0 {
        return Err(last_error("InternetSetOption"));
    }
    unsafe {
        InternetSetOptionW(null(), INTERNET_OPTION_SETTINGS_CHANGED, null(), 0);
        InternetSetOptionW(null(), INTERNET_OPTION_REFRESH, null(), 0);
    }
    Ok(())
}

/// What this process sees, which can differ from what other programs see.
fn read_proxy() -> Outcome {
    let mut options: [INTERNET_PER_CONN_OPTIONW; 2] = unsafe { zeroed() };
    options[0].dwOption = INTERNET_PER_CONN_FLAGS;
    options[1].dwOption = INTERNET_PER_CONN_PROXY_SERVER;
    let mut list = option_list(&mut options);
    let mut size = list.dwSize;
    let done = unsafe {
        InternetQueryOptionW(
            null(),
            INTERNET_OPTION_PER_CONNECTION_OPTION,
            (&raw mut list).cast(),
            &mut size,
        )
    };
    if done == 0 {
        return Err(last_error("InternetQueryOption"));
    }
    let (flags, text) = unsafe { (options[0].Value.dwValue, options[1].Value.pszValue) };
    let mut server = String::new();
    if !text.is_null() {
        let len = (0..)
            .take_while(|&i| unsafe { *text.add(i) } != 0)
            .count();
        server = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        unsafe { GlobalFree(text.cast()) };
    }
    Ok(format!("sees flags={flags} server={server}"))
}

// ── Policy that keeps Wi-Fi connected ───────────────────────────────────────

fn set_policy() -> Outcome {
    let zero = 0u32;
    let code = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            wide(POLICY_KEY).as_ptr(),
            wide(POLICY_VALUE).as_ptr(),
            REG_DWORD,
            (&raw const zero).cast(),
            size_of::<u32>() as u32,
        )
    };
    match code {
        0 => Ok("written".into()),
        code => Err(format!("RegSetKeyValue failed, code {code}")),
    }
}

/// The route the real app would take: Windows' own reg.exe behind a UAC prompt.
fn set_policy_elevated() -> Outcome {
    let (verb, file) = (wide("runas"), wide("reg.exe"));
    let args = wide(&format!(
        r"add HKLM\{POLICY_KEY} /v {POLICY_VALUE} /t REG_DWORD /d 0 /f /reg:64"
    ));
    let mut info: SHELLEXECUTEINFOW = unsafe { zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = args.as_ptr();
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(last_error("ShellExecuteEx"));
    }
    wait(info.hProcess, "reg.exe")
}

fn wait(process: HANDLE, name: &str) -> Outcome {
    let mut code = u32::MAX;
    unsafe {
        WaitForSingleObject(process, 30_000);
        GetExitCodeProcess(process, &mut code);
        CloseHandle(process);
    }
    match code {
        0 => Ok(format!("{name} finished")),
        code => Err(format!("{name} exited with {code}")),
    }
}

// ── Networking ──────────────────────────────────────────────────────────────

/// Connects out through one chosen adapter, as dualnet does for every link.
fn pin_socket() -> Outcome {
    let ip = u32::from_ne_bytes([1, 1, 1, 1]);
    let mut index = 0;
    let code = unsafe { GetBestInterface(ip, &mut index) };
    if code != 0 {
        return Err(format!("GetBestInterface failed, code {code}"));
    }
    unsafe {
        let mut data = zeroed();
        ws::WSAStartup(0x0202, &mut data);
        let socket = ws::socket(ws::AF_INET.into(), ws::SOCK_STREAM, ws::IPPROTO_TCP);
        // IP_UNICAST_IF takes the adapter index in network byte order.
        let wanted = index.to_be_bytes();
        let pinned = ws::setsockopt(
            socket,
            ws::IPPROTO_IP,
            ws::IP_UNICAST_IF,
            wanted.as_ptr(),
            4,
        );
        if pinned != 0 {
            let code = ws::WSAGetLastError();
            return Err(format!("IP_UNICAST_IF failed, code {code}"));
        }
        let mut to: ws::SOCKADDR_IN = zeroed();
        to.sin_family = ws::AF_INET;
        to.sin_port = 443u16.to_be();
        to.sin_addr.S_un.S_addr = ip;
        let size = size_of::<ws::SOCKADDR_IN>() as i32;
        let connected = ws::connect(socket, (&raw const to).cast(), size);
        let code = ws::WSAGetLastError();
        ws::closesocket(socket);
        match connected {
            0 => Ok(format!("connected through adapter {index}")),
            _ => Err(format!("connect failed, code {code}")),
        }
    }
}

/// Answers one connection, to show that other programs can reach the proxy.
fn serve(port: &str) -> Outcome {
    let text = |e: std::io::Error| e.to_string();
    let listener = TcpListener::bind(format!("127.0.0.1:{port}")).map_err(text)?;
    listener.set_nonblocking(true).map_err(text)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok((mut client, _)) = listener.accept() {
            client.write_all(b"ok").map_err(text)?;
            return Ok("answered a client".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err("nobody connected".into())
}

// ── Leaving the package ─────────────────────────────────────────────────────

fn breakaway(report: &str, action: &[String]) -> Outcome {
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let mut command = wide(&format!(
        "\"{}\" \"{report}\" {}",
        exe.display(),
        action.join(" ")
    ));
    let policy = PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_ENABLE_PROCESS_TREE;
    unsafe {
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list: LPPROC_THREAD_ATTRIBUTE_LIST = storage.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(list, 1, 0, &mut size) == 0
            || UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY as usize,
                (&raw const policy).cast(),
                size_of::<u32>(),
                null_mut(),
                null(),
            ) == 0
        {
            return Err(last_error("breakaway attribute"));
        }
        let mut startup: STARTUPINFOEXW = zeroed();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = list;
        let mut child: PROCESS_INFORMATION = zeroed();
        let started = CreateProcessW(
            null(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT,
            null(),
            null(),
            (&raw const startup).cast(),
            &mut child,
        );
        if started == 0 {
            return Err(last_error("CreateProcess"));
        }
        CloseHandle(child.hThread);
        wait(child.hProcess, "child")
    }
}
