//! Finds the internet links on this PC and picks one for each new connection.

use std::ffi::c_void;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::windows::io::AsRawSocket;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpSocket, TcpStream, lookup_host};
use tokio::time::{sleep, timeout};
use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, IP_UNICAST_IF, IPPROTO_IP, SOCKADDR_IN, setsockopt,
};

use crate::system::from_wide;

/// Interface types that carry real internet traffic. VPN and tunnel adapters
/// (Tailscale, OpenVPN, WireGuard) are virtual and ride on top of these.
const PHYSICAL_TYPES: [u32; 5] = [
    6,  // Ethernet, also USB and Bluetooth tethering
    71, // Wi-Fi
    23, // PPP
    243, 244, // mobile broadband
];
const PROBE_TARGETS: [Ipv4Addr; 3] =
    [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8), Ipv4Addr::new(9, 9, 9, 9)];
const SCAN_EVERY: Duration = Duration::from_secs(3);
/// Every link is checked for internet access on each fifth scan.
const SCANS_PER_CHECK: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Checking,
    Online,
    Offline,
}

#[derive(Debug)]
pub struct Link {
    pub name: String,
    pub ip: Ipv4Addr,
    index: u32,
    checked: AtomicBool,
    online: AtomicBool,
    active: AtomicUsize,
    sent: AtomicU64,
    received: AtomicU64,
}

impl Link {
    pub fn new(name: impl Into<String>, index: u32, ip: Ipv4Addr) -> Self {
        Self {
            name: name.into(),
            ip,
            index,
            checked: AtomicBool::new(false),
            online: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            sent: AtomicU64::new(0),
            received: AtomicU64::new(0),
        }
    }

    pub fn state(&self) -> State {
        match (self.checked.load(Relaxed), self.online.load(Relaxed)) {
            (false, _) => State::Checking,
            (true, true) => State::Online,
            (true, false) => State::Offline,
        }
    }

    pub fn active(&self) -> usize {
        self.active.load(Relaxed)
    }

    pub fn sent(&self) -> u64 {
        self.sent.load(Relaxed)
    }

    pub fn received(&self) -> u64 {
        self.received.load(Relaxed)
    }

    pub fn add_sent(&self, bytes: usize) {
        self.sent.fetch_add(bytes as u64, Relaxed);
    }

    pub fn add_received(&self, bytes: usize) {
        self.received.fetch_add(bytes as u64, Relaxed);
    }

    /// Connects through this link, whatever the Windows route metrics say.
    async fn connect(&self, to: SocketAddrV4, limit: Duration) -> io::Result<TcpStream> {
        let socket = TcpSocket::new_v4()?;
        // The option takes the interface index in network byte order.
        let index = self.index.to_be_bytes();
        let pinned = unsafe {
            setsockopt(
                socket.as_raw_socket() as _,
                IPPROTO_IP,
                IP_UNICAST_IF,
                index.as_ptr(),
                index.len() as i32,
            )
        };
        if pinned != 0 {
            return Err(io::Error::last_os_error());
        }
        socket.bind((self.ip, 0).into())?;
        timeout(limit, socket.connect(to.into())).await?
    }

    pub async fn check(&self) {
        let mut online = false;
        for target in PROBE_TARGETS {
            let to = SocketAddrV4::new(target, 443);
            if self.connect(to, Duration::from_secs(3)).await.is_ok() {
                online = true;
                break;
            }
        }
        self.online.store(online, Relaxed);
        self.checked.store(true, Relaxed);
    }
}

/// One connection's claim on a link: it counts as busy until this is dropped.
#[derive(Debug)]
pub struct Lease(Arc<Link>);

impl Lease {
    fn new(link: Arc<Link>) -> Self {
        link.active.fetch_add(1, Relaxed);
        Self(link)
    }
}

impl std::ops::Deref for Lease {
    type Target = Link;
    fn deref(&self) -> &Link {
        &self.0
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Relaxed);
    }
}

/// Spreads outgoing connections across every online link.
#[derive(Debug, Default)]
pub struct Pool {
    links: Mutex<Vec<Arc<Link>>>,
    turn: AtomicUsize,
}

impl Pool {
    pub fn new(links: Vec<Arc<Link>>) -> Self {
        Self { links: Mutex::new(links), turn: AtomicUsize::new(0) }
    }

    pub fn links(&self) -> Vec<Arc<Link>> {
        self.links.lock().unwrap().clone()
    }

    /// Keeps the list of links current, for as long as the program runs.
    pub async fn watch(self: Arc<Self>) {
        loop {
            for scan in 1..=SCANS_PER_CHECK {
                sleep(SCAN_EVERY).await;
                self.scan(scan == SCANS_PER_CHECK);
            }
        }
    }

    /// Looks for links now, and checks the new ones (or all) for internet access
    /// in the background. Must be called inside the async runtime.
    pub fn scan(&self, check_all: bool) {
        let new = self.rescan();
        for link in if check_all { self.links() } else { new } {
            tokio::spawn(async move { link.check().await });
        }
    }

    /// Returns the links that were not there before.
    fn rescan(&self) -> Vec<Arc<Link>> {
        let Ok(found) = discover() else {
            return Vec::new(); // keep the links we know
        };
        let mut links = self.links.lock().unwrap();
        let mut new = Vec::new();
        let mut current: Vec<_> = found
            .into_iter()
            .map(|(name, index, ip)| {
                let known = links.iter().find(|l| l.name == name && l.index == index && l.ip == ip);
                known.cloned().unwrap_or_else(|| {
                    let link = Arc::new(Link::new(name, index, ip));
                    new.push(link.clone());
                    link
                })
            })
            .collect();
        current.sort_by(|a, b| a.name.cmp(&b.name));
        *links = current;
        new
    }

    /// The online link with the fewest active connections, rotating ties.
    fn pick(&self, tried: &[Arc<Link>]) -> Option<Lease> {
        let mut online = self.links();
        online.retain(|l| l.state() == State::Online && !tried.iter().any(|t| Arc::ptr_eq(t, l)));
        if online.is_empty() {
            return None;
        }
        let turn = self.turn.fetch_add(1, Relaxed) % online.len();
        online.rotate_left(turn);
        let link = online.into_iter().min_by_key(|l| l.active())?;
        Some(Lease::new(link))
    }

    /// Connects to a host. Local, LAN, Tailscale and IPv6-only destinations use
    /// normal Windows routing, and so have no lease.
    pub async fn dial(&self, host: &str, port: u16) -> io::Result<(TcpStream, Option<Lease>)> {
        let addresses: Vec<SocketAddr> = lookup_host((host, port)).await?.collect();
        let mut v4: Vec<SocketAddrV4> = Vec::new();
        for address in &addresses {
            if let SocketAddr::V4(a) = address
                && !v4.contains(a)
            {
                v4.push(*a);
            }
        }
        if !v4.is_empty() && !v4.iter().any(|a| is_local(*a.ip())) {
            let mut tried = Vec::new();
            let mut error = None;
            while let Some(lease) = self.pick(&tried) {
                for to in v4.iter().take(2) {
                    match lease.connect(*to, Duration::from_secs(8)).await {
                        Ok(stream) => return Ok((stream, Some(lease))),
                        Err(e) => error = Some(e),
                    }
                }
                let link = lease.0.clone();
                tried.push(link.clone());
                tokio::spawn(async move { link.check().await });
            }
            if let Some(e) = error {
                return Err(e);
            }
        }
        let normal = TcpStream::connect(&addresses[..]);
        Ok((timeout(Duration::from_secs(15), normal).await??, None))
    }
}

/// Addresses that an internet link cannot reach, including Tailscale's.
fn is_local(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        || (a == 100 && b & 0xc0 == 64) // 100.64.0.0/10
        || (a == 198 && b & 0xfe == 18) // 198.18.0.0/15
}

/// Name, interface index and address of each adapter that is up, physical and
/// has a default gateway.
fn discover() -> io::Result<Vec<(String, u32, Ipv4Addr)>> {
    const IF_OPER_STATUS_UP: i32 = 1;
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 << 10;
    // u64s, because the structures that Windows writes here hold pointers.
    let mut buffer: Vec<u64>;
    loop {
        buffer = vec![0; (size as usize).div_ceil(8)];
        let first = buffer.as_mut_ptr().cast();
        match unsafe {
            GetAdaptersAddresses(AF_INET.into(), flags, null::<c_void>(), first, &mut size)
        } {
            ERROR_SUCCESS => break,
            ERROR_BUFFER_OVERFLOW => {}
            code => return Err(io::Error::from_raw_os_error(code as i32)),
        }
    }
    let mut found = Vec::new();
    let mut next = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while let Some(adapter) = unsafe { next.as_ref() } {
        next = adapter.Next;
        if adapter.OperStatus != IF_OPER_STATUS_UP
            || !PHYSICAL_TYPES.contains(&adapter.IfType)
            || adapter.FirstGatewayAddress.is_null()
        {
            continue;
        }
        let mut entry = adapter.FirstUnicastAddress.cast_const();
        while let Some(address) = unsafe { entry.as_ref() } {
            entry = address.Next;
            let socket = unsafe { &*address.Address.lpSockaddr.cast::<SOCKADDR_IN>() };
            let ip = Ipv4Addr::from(unsafe { socket.sin_addr.S_un.S_addr }.to_ne_bytes());
            if socket.sin_family == AF_INET && !ip.is_link_local() {
                let name = unsafe { from_wide(adapter.FriendlyName) };
                let index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
                found.push((name, index, ip));
                break;
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(name: &str, online: bool, active: usize) -> Arc<Link> {
        let link = Link::new(name, 1, Ipv4Addr::new(192, 0, 2, 1));
        link.checked.store(true, Relaxed);
        link.online.store(online, Relaxed);
        link.active.store(active, Relaxed);
        Arc::new(link)
    }

    #[test]
    fn picks_the_least_busy_online_link() {
        let (a, b, c) = (link("a", true, 5), link("b", true, 1), link("c", false, 0));
        let pool = Pool::new(vec![a.clone(), b.clone(), c]);
        assert_eq!(pool.pick(&[]).unwrap().name, "b");
        assert_eq!(pool.pick(std::slice::from_ref(&b)).unwrap().name, "a");
        assert!(pool.pick(&[a, b]).is_none(), "c is offline");
    }

    #[test]
    fn a_burst_is_spread_evenly_before_anything_connects() {
        let links = vec![link("a", true, 0), link("b", true, 0), link("c", true, 0)];
        let pool = Pool::new(links.clone());
        let leases: Vec<_> = (0..9).map(|_| pool.pick(&[]).unwrap()).collect();
        assert!(links.iter().all(|l| l.active() == 3));
        drop(leases);
        assert!(links.iter().all(|l| l.active() == 0));
    }

    #[test]
    fn quiet_links_take_turns() {
        let pool = Pool::new(vec![link("a", true, 0), link("b", true, 0)]);
        let names: Vec<_> = (0..4).map(|_| pool.pick(&[]).unwrap().name.clone()).collect();
        assert_eq!(names, ["a", "b", "a", "b"]);
    }

    #[test]
    fn local_addresses_use_normal_routing() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "172.16.0.1",
            "172.31.255.255",
            "169.254.1.1",
            "100.64.0.0",
            "100.127.255.255",
            "0.0.0.0",
            "198.18.0.1",
            "198.19.255.255",
            "255.255.255.255",
        ] {
            assert!(is_local(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.0",
            "172.15.0.1",
            "172.32.0.1",
            "198.17.0.1",
            "198.20.0.1",
            "223.255.255.255",
        ] {
            assert!(!is_local(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn a_link_is_checking_until_its_first_check() {
        let link = Link::new("a", 1, Ipv4Addr::LOCALHOST);
        assert_eq!(link.state(), State::Checking);
        link.checked.store(true, Relaxed);
        assert_eq!(link.state(), State::Offline);
    }

    // These need the internet: `cargo test -- --ignored`

    async fn real_link() -> Arc<Link> {
        for link in Pool::default().rescan() {
            link.check().await;
            if link.state() == State::Online {
                return link;
            }
        }
        panic!("no link is online");
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn two_links_share_real_connections() {
        let real = real_link().await;
        let twin = || {
            let link = Link::new("twin", real.index, real.ip);
            link.checked.store(true, Relaxed);
            link.online.store(true, Relaxed);
            Arc::new(link)
        };
        let (a, b) = (twin(), twin());
        let pool = Pool::new(vec![a.clone(), b.clone()]);
        let mut open = Vec::new();
        for _ in 0..6 {
            open.push(pool.dial("example.com", 443).await.unwrap());
        }
        assert_eq!((a.active(), b.active()), (3, 3));
        for (stream, _) in &open {
            assert_eq!(stream.local_addr().unwrap().ip(), a.ip);
        }
        drop(open);
        assert_eq!((a.active(), b.active()), (0, 0));
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn a_dead_link_hands_over_to_a_working_one() {
        let good = real_link().await;
        // Still marked online, but its address is no longer on this PC.
        let dead = link("dead", true, 0);
        let pool = Pool::new(vec![dead.clone(), good.clone()]);
        for _ in 0..2 {
            let (_stream, lease) = pool.dial("example.com", 443).await.unwrap();
            assert_eq!(lease.unwrap().name, good.name);
        }
        assert_eq!((dead.active(), good.active()), (0, 0));
        for _ in 0..100 {
            if dead.state() == State::Offline {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
        panic!("the dead link still counts as online");
    }
}
