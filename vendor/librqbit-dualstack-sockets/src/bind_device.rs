#[cfg(test)]
pub(crate) mod tests;

use crate::Error;
use std::{
    ffi::CString,
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    str::FromStr,
    sync::Arc,
};

use futures::future::BoxFuture;

/// Resolves host names without leaving the bound device. The OS resolver ignores the binding.
pub trait HostResolver: Send + Sync {
    fn resolve(&self, host: String) -> BoxFuture<'static, std::io::Result<Vec<IpAddr>>>;
}

#[derive(Clone)]
pub struct BindDevice {
    #[allow(unused)]
    index: NonZeroU32,
    #[allow(unused)]
    name: CString,
    #[cfg(windows)]
    ipv4: std::net::Ipv4Addr,
    resolver: Option<Arc<dyn HostResolver>>,
}

impl std::fmt::Debug for BindDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BindDevice")
            .field("index", &self.index)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl BindDevice {
    #[cfg(not(windows))]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        let name = CString::new(name).map_err(|_| Error::BindDeviceInvalid)?;

        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        let index = NonZeroU32::new(index)
            .ok_or_else(|| Error::BindDeviceInvalidError(std::io::Error::last_os_error()))?;
        Ok(Self {
            index,
            name,
            resolver: None,
        })
    }

    #[cfg(windows)]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        use network_interface::{NetworkInterface, NetworkInterfaceConfig};
        use std::net::IpAddr;

        let not_found = || {
            Error::BindDeviceInvalidError(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "adapter not found or has no IPv4 address",
            ))
        };
        let nic = NetworkInterface::show()
            .map_err(|e| Error::BindDeviceInvalidError(std::io::Error::other(e.to_string())))?
            .into_iter()
            .find(|nic| nic.name == name)
            .ok_or_else(not_found)?;
        let ipv4 = nic
            .addr
            .iter()
            .find_map(|a| match a.ip() {
                IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_link_local() => Some(ip),
                _ => None,
            })
            .ok_or_else(not_found)?;
        Ok(Self {
            index: NonZeroU32::new(nic.index).ok_or(Error::BindDeviceInvalid)?,
            name: CString::new(name).map_err(|_| Error::BindDeviceInvalid)?,
            ipv4,
            resolver: None,
        })
    }

    pub fn with_resolver(mut self, resolver: Option<Arc<dyn HostResolver>>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Resolve with `bind_device`'s own resolver, if it has one. Its errors never fall back to the
    /// OS resolver, as that could go out through another device.
    pub async fn lookup_host(
        bind_device: Option<&Self>,
        host: &str,
        port: u16,
    ) -> std::io::Result<Vec<SocketAddr>> {
        if let Some(r) = bind_device.and_then(|bd| bd.resolver.as_ref()) {
            if let Ok(ip) = host.parse::<IpAddr>() {
                return Ok(vec![(ip, port).into()]);
            }
            let ips = r.resolve(host.to_owned()).await?;
            return Ok(ips.into_iter().map(|ip| (ip, port).into()).collect());
        }
        Ok(tokio::net::lookup_host((host, port)).await?.collect())
    }

    /// The adapter's IPv4 address at the time this was created.
    #[cfg(windows)]
    pub fn ipv4(&self) -> std::net::Ipv4Addr {
        self.ipv4
    }

    pub fn index(&self) -> NonZeroU32 {
        self.index
    }

    pub fn name(&self) -> &str {
        // We constructed from a string so this can't fail
        unsafe { std::str::from_utf8_unchecked(self.name.to_bytes()) }
    }

    #[cfg(target_os = "macos")]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        if is_v6 {
            sref.bind_device_by_index_v6(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        } else {
            sref.bind_device_by_index_v4(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    pub fn bind_sref(&self, sref: &socket2::Socket, _is_v6: bool) -> crate::Result<()> {
        let name = self.name.as_bytes_with_nul();
        sref.bind_device(Some(name))
            .map_err(Error::BindDeviceSetDeviceError)
    }

    /// Only IPv4 is supported on Windows: IPv6 fails instead of going out unbound.
    #[cfg(windows)]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        use std::os::windows::io::AsRawSocket;

        const IPPROTO_IP: libc::c_int = 0;
        const IP_UNICAST_IF: libc::c_int = 31;

        if is_v6 {
            return Err(Error::BindDeviceNotSupported);
        }
        // For IPv4 the interface index is expected in network byte order.
        let index: u32 = self.index.get().to_be();
        let ret = unsafe {
            libc::setsockopt(
                sref.as_raw_socket() as _,
                IPPROTO_IP,
                IP_UNICAST_IF,
                (&raw const index).cast(),
                size_of::<u32>() as _,
            )
        };
        if ret != 0 {
            return Err(Error::BindDeviceSetDeviceError(
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
}

impl FromStr for BindDevice {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new_from_name(s)
    }
}
