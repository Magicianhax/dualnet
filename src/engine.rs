//! The proxy in the background, switched on and off from the outside.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinHandle;

use crate::links::Pool;
use crate::{proxy, system};

pub const PORT: u16 = 8080;

pub struct Engine {
    pub pool: Arc<Pool>,
    runtime: Runtime,
    port: u16,
    /// Whether switching on also points Windows at the proxy.
    system_proxy: bool,
    server: Option<(SocketAddr, JoinHandle<()>)>,
}

impl Engine {
    /// Links are watched from here on, so they show while the proxy is off.
    pub fn new(port: u16, system_proxy: bool) -> io::Result<Self> {
        let runtime = Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let pool = Arc::new(Pool::default());
        {
            let _inside = runtime.enter();
            pool.scan(true);
        }
        runtime.spawn(pool.clone().watch());
        Ok(Self { pool, runtime, port, system_proxy, server: None })
    }

    pub fn address(&self) -> Option<SocketAddr> {
        self.server.as_ref().map(|(address, _)| *address)
    }

    pub fn is_on(&self) -> bool {
        self.server.is_some()
    }

    /// Fails when the port is taken.
    pub fn start(&mut self) -> io::Result<()> {
        if self.is_on() {
            return Ok(());
        }
        let listen = TcpListener::bind(("127.0.0.1", self.port));
        let listener = self.runtime.block_on(listen)?;
        let address = listener.local_addr()?;
        if self.system_proxy {
            system::use_proxy(&address.to_string())?;
            std::thread::spawn(system::offer_wifi_setup);
        }
        let task = self.runtime.spawn(proxy::serve(listener, self.pool.clone()));
        self.server = Some((address, task));
        Ok(())
    }

    /// Open connections carry on until they finish.
    pub fn stop(&mut self) -> io::Result<()> {
        if self.system_proxy {
            system::restore_proxy()?; // first, so nothing new comes here
        }
        if let Some((_, task)) = self.server.take() {
            task.abort();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    #[test]
    fn switches_on_and_off() {
        let mut engine = Engine::new(0, false).unwrap();
        assert!(!engine.is_on());
        engine.start().unwrap();
        let address = engine.address().unwrap();
        assert_ne!(address.port(), 0);
        TcpStream::connect(address).unwrap();
        engine.start().unwrap();
        assert_eq!(engine.address(), Some(address), "starting twice changes nothing");
        engine.stop().unwrap();
        assert!(!engine.is_on());
    }

    #[test]
    fn a_taken_port_is_reported() {
        let mut first = Engine::new(0, false).unwrap();
        first.start().unwrap();
        let mut second = Engine::new(first.address().unwrap().port(), false).unwrap();
        let error = second.start().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert!(!second.is_on());
    }
}
