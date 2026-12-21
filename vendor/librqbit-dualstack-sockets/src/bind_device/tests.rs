use std::{net::SocketAddr, time::Duration};

use network_interface::{NetworkInterface, NetworkInterfaceConfig};
use tokio::time::timeout;

use crate::{BindDevice, ConnectOpts, tcp_connect};

pub fn find_localhost_name() -> String {
    let nics = NetworkInterface::show().unwrap();
    nics.into_iter()
        .find(|nic| nic.addr.iter().any(|a| a.ip().is_loopback()))
        .map(|nic| nic.name)
        .expect("expected to find loopback interface")
}

const TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(not(windows))]
#[tokio::test]
async fn test_bind_to_device() {
    let bd_name = find_localhost_name();
    println!("localhost interface name: {bd_name}");
    let bd = BindDevice::new_from_name(&bd_name).expect("expected to create BindDevice");
    println!("bd: {bd:?}");
    let test_addr: SocketAddr = "1.1.1.1:80".parse().unwrap();
    drop(
        timeout(TIMEOUT, tcp_connect(test_addr, ConnectOpts::default()))
            .await
            .expect("unexpected timeout")
            .expect("expected to connect without BD"),
    );

    println!("connected successfully. now will try with bind_device");

    let res = timeout(
        TIMEOUT,
        tcp_connect(
            test_addr,
            ConnectOpts {
                bind_device: Some(&bd),
                ..Default::default()
            },
        ),
    )
    .await;

    #[cfg(target_os = "macos")]
    match &res {
        Ok(Ok(_)) => panic!("expected an error"),
        Ok(Err(e)) => {
            println!("error: {e:#}");
        }
        Err(_) => {
            panic!("unexpected timeout")
        }
    }

    #[cfg(not(target_os = "macos"))]
    match &res {
        Ok(Ok(_)) => panic!("expected an error"),
        Ok(Err(e)) => {
            println!("error: {e:#}");
        }
        Err(_) => {
            println!(
                "timeout, this is expected on linux, as SO_BINDTODEVICE would route the packet via lo"
            )
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::{BindOpts, TcpListener, UdpSocket};
    use std::net::{IpAddr, Ipv6Addr};

    fn opts(bd: &BindDevice) -> BindOpts<'_> {
        BindOpts {
            device: Some(bd),
            ..Default::default()
        }
    }

    #[test]
    fn unknown_device_fails() {
        assert!(BindDevice::new_from_name("does not exist").is_err());
    }

    #[tokio::test]
    async fn sockets_use_only_the_device_address() {
        let bd = BindDevice::new_from_name(&find_localhost_name()).unwrap();
        let any = (Ipv6Addr::UNSPECIFIED, 0).into();

        let listener = TcpListener::bind_tcp(any, opts(&bd)).unwrap();
        assert_eq!(listener.bind_addr().ip(), IpAddr::V4(bd.ipv4()));
        assert!(!listener.is_dualstack());

        let conn = tcp_connect(
            listener.bind_addr(),
            ConnectOpts {
                bind_device: Some(&bd),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.local_addr().unwrap().ip(), IpAddr::V4(bd.ipv4()));

        let udp = UdpSocket::bind_udp(any, opts(&bd)).unwrap();
        assert_eq!(udp.bind_addr().ip(), IpAddr::V4(bd.ipv4()));
        assert!(udp.send_to(b"x", "[::1]:9".parse().unwrap()).await.is_err());
    }

    #[tokio::test]
    async fn cannot_leave_through_another_device() {
        // Bound to loopback, an address outside of it must not be reachable.
        let bd = BindDevice::new_from_name(&find_localhost_name()).unwrap();
        let outside: SocketAddr = "1.1.1.1:80".parse().unwrap();
        let co = ConnectOpts {
            bind_device: Some(&bd),
            ..Default::default()
        };
        assert!(!matches!(timeout(TIMEOUT, tcp_connect(outside, co)).await, Ok(Ok(_))));
        assert!(tcp_connect("[::1]:80".parse().unwrap(), co).await.is_err());
    }
}
