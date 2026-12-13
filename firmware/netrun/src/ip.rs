//! The station's IPv4 on the radio: every received frame passes [`run`] (the firmware's
//! `net_task`, PRO core). TCP segments go to our TCP ([`crate::tcp`]); this module answers the
//! rest a client needs — ARP (our address asked for; the neighbours learnt from every packet),
//! the DHCP client (the address, gateway and DNS servers, renewed in time), DNS lookups
//! ([`lookup`]) and pings. Anything else is dropped. The protocols themselves, without I/O,
//! are `crates/nettcp` (`wire`, `dhcp`, `dns`); here are the radio, the timers and the wakers.
//!
//! The state is one static behind a critical section, taken briefly and never across an
//! `await`; frames are dropped outside it. Only the receive loop and the TCP segments' way are
//! hot (the network task's poll is in IRAM, `firmware/iram.x`): everything else here is kept
//! out of it (`inline(never)`, in flash).
use core::{cell::RefCell, future::poll_fn, net::Ipv4Addr, task::Poll};

use critical_section::Mutex;
use embassy_futures::select::{Either, select};
use embassy_net_driver::{Driver, LinkState};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, waitqueue::WakerRegistration};
use embassy_time::{Duration, Instant, Timer};
use esp_radio::wifi::{self as radio, RxFrame};
use nettcp::{
    Neighbors,
    dhcp::{self, Lease},
    dns,
    wire::{self, Datagram, ETH_HDR, IP_HDR, Kind, UDP_HDR},
};

use crate::tcp;

/// Where a datagram's payload starts in a frame we send.
const UDP_AT: usize = ETH_HDR + IP_HDR + UDP_HDR;

struct Net {
    mac: [u8; 6],
    nb: Neighbors,
    dhcp: dhcp::Client,
    lease: Option<Lease>,
    ip_id: u16,
    /// [`wait_up`]'s task.
    up: WakerRegistration,
    /// The DNS lookup in progress: our port, its id, the answer once it is in, and its task.
    dns: Option<(
        u16,
        u16,
        Option<Result<wire::Ip, dns::Error>>,
        WakerRegistration,
    )>,
}

static NET: Mutex<RefCell<Net>> = Mutex::new(RefCell::new(Net {
    mac: [0; 6],
    nb: Neighbors::new(),
    dhcp: dhcp::Client::new([0; 6], 0),
    lease: None,
    ip_id: 0,
    up: WakerRegistration::new(),
    dns: None,
}));

fn with<R>(f: impl FnOnce(&mut Net) -> R) -> R {
    critical_section::with(|cs| f(&mut NET.borrow_ref_mut(cs)))
}

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// Hand a frame to the radio (it copies it); without room it is lost, as on a busy link.
fn send(frame: &mut [u8]) {
    if !radio::sta_send(frame) {
        tcp::TX_LOST.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// The lease in force: our address, the gateway, the DNS servers. `None` while there is none.
pub fn config() -> Option<Lease> {
    with(|n| n.lease)
}

/// Waits until there is an address.
pub async fn wait_up() {
    poll_fn(|cx| {
        with(|n| {
            if n.lease.is_some() {
                Poll::Ready(())
            } else {
                n.up.register(cx.waker());
                Poll::Pending
            }
        })
    })
    .await
}

/// Our address and the next hop to `dst` (`dst` itself on our subnet, else the gateway).
pub fn route(dst: wire::Ip) -> Option<(wire::Ip, wire::Ip)> {
    let l = config()?;
    let mask = u32::MAX.checked_shl(32 - u32::from(l.prefix)).unwrap_or(0);
    let on_link = u32::from_be_bytes(dst) & mask == u32::from_be_bytes(l.ip) & mask;
    Some((l.ip, if on_link { dst } else { l.gateway? }))
}

/// The next hop's MAC address: learnt, or asked for (three ARP requests, half a second apart).
pub async fn resolve(ip: wire::Ip) -> Option<[u8; 6]> {
    for _ in 0..3 {
        if let Some(m) = with(|n| n.nb.get(ip)) {
            return Some(m);
        }
        let (mac, me) = with(|n| (n.mac, n.lease.map_or([0; 4], |l| l.ip)));
        let mut buf = [0u8; 64];
        let len = wire::write_arp_request(&mut buf, mac, me, ip);
        send(&mut buf[..len]);
        for _ in 0..20 {
            Timer::after(Duration::from_millis(25)).await;
            if let Some(m) = with(|n| n.nb.get(ip)) {
                return Some(m);
            }
        }
    }
    None
}

/// A new lease (or none): connections on an address that is gone end (`tcp::timers`).
fn set_lease(n: &mut Net, lease: Option<Lease>) {
    if lease == n.lease {
        return;
    }
    match &lease {
        Some(l) => log::info!(
            "net: address {}/{}, gateway {:?}, DNS {:?}, lease {} s",
            Ipv4Addr::from(l.ip),
            l.prefix,
            l.gateway.map(Ipv4Addr::from),
            &l.dns.map(Ipv4Addr::from)[..usize::from(l.n_dns)],
            l.lease_s
        ),
        None => log::info!("net: no address"),
    }
    n.lease = lease;
    if lease.is_some() {
        n.up.wake();
    }
}

/// Bring-up (`dhcp renew`): the lease is renewed now, as at T1.
pub fn renew_now() {
    with(|n| n.dhcp.renew_now(now_ms()));
    // (sent from here; the server's answer sets the network task's timer)
    dhcp_poll();
}

/// The DHCP client's timers: what is due is sent.
#[inline(never)]
fn dhcp_poll() {
    let mut buf = [0u8; UDP_AT + dhcp::MAX_MSG];
    let now = now_ms();
    let len = with(|n| {
        let tx = n.dhcp.poll(now, &mut buf[UDP_AT..]);
        // (a lease that ran out is gone)
        let lease = n.dhcp.lease();
        set_lease(n, lease);
        let tx = tx?;
        let src = n.lease.map_or([0; 4], |l| l.ip);
        // (renewing: the server's address if it is known, else to everybody)
        let dst_mac = n.nb.get(tx.dst).unwrap_or([0xff; 6]);
        n.ip_id = n.ip_id.wrapping_add(1);
        Some(wire::write_udp(
            &mut buf,
            (n.mac, dst_mac),
            (src, dhcp::CLIENT_PORT),
            (tx.dst, dhcp::SERVER_PORT),
            tx.len,
            n.ip_id,
        ))
    });
    if let Some(len) = len {
        send(&mut buf[..len]);
    }
}

/// A received datagram; `true` if the DHCP client's timers may have changed.
#[inline(never)]
fn udp(d: Datagram, frame: RxFrame) -> bool {
    let msg = &frame.as_slice()[d.start..d.end];
    if (d.src_port, d.dst_port) == (dhcp::SERVER_PORT, dhcp::CLIENT_PORT) {
        let now = now_ms();
        with(|n| {
            let renewals = n.dhcp.renewals;
            if n.dhcp.input(msg, now) {
                let lease = n.dhcp.lease();
                set_lease(n, lease);
            } else if n.dhcp.renewals != renewals {
                log::info!("net: lease renewed, {} s", n.lease.map_or(0, |l| l.lease_s));
            }
        });
        return true;
    }
    if d.src_port == dns::PORT {
        with(|n| {
            let me = n.lease.map(|l| l.ip);
            if let Some((port, id, answer, task)) = &mut n.dns
                && *port == d.dst_port
                && me == Some(d.dst)
                && let Some(a) = dns::answer(msg, *id)
            {
                *answer = Some(a);
                task.wake();
            }
        });
    }
    false
}

/// An ARP packet: its sender learnt; a request for our address answered.
#[inline(never)]
fn arp(op: u16, sender_mac: [u8; 6], sender_ip: wire::Ip, target_ip: wire::Ip) {
    let (mac, me) = with(|n| {
        n.nb.learn(sender_ip, sender_mac);
        (n.mac, n.lease.map(|l| l.ip))
    });
    if op == 1 && me == Some(target_ip) {
        let mut buf = [0u8; 64];
        let len = wire::write_arp_reply(&mut buf, mac, target_ip, sender_mac, sender_ip);
        send(&mut buf[..len]);
    }
}

/// A ping: answered in its own frame if it is for our address.
#[inline(never)]
fn ping(dst: wire::Ip, mut frame: RxFrame) {
    let (mac, me) = with(|n| (n.mac, n.lease.map(|l| l.ip)));
    if me == Some(dst) {
        let len = wire::echo_reply(frame.as_mut_slice(), mac);
        send(&mut frame.as_mut_slice()[..len]);
    }
}

/// The link has come up or gone down: another network, perhaps — other neighbours, a new lease.
#[inline(never)]
fn link(up: bool) {
    with(|n| {
        n.nb.clear();
        if up {
            n.dhcp.restart(now_ms());
        } else {
            n.dhcp.stop();
        }
        set_lease(n, None);
    });
}

/// The received frames, as long as the radio has any (registered for its wake first). `true`
/// if the DHCP client's timers may have changed.
fn receive(cx: &core::task::Context<'_>) -> bool {
    radio::sta_rx_register_waker(cx.waker());
    let (mut tcp, mut retime) = (false, false);
    let every = tcp::FEED_EVERY.load(core::sync::atomic::Ordering::Relaxed);
    let mut segs = 0u8;
    while let Some(frame) = radio::sta_rx_pop() {
        match wire::classify(frame.as_slice()) {
            Kind::Tcp(seg) => {
                tcp::input(seg, frame);
                tcp = true;
                // (the reader is fed during a long batch, not only after it)
                segs += 1;
                if segs == every {
                    segs = 0;
                    tcp::pump_feed();
                }
            }
            Kind::Arp {
                op,
                sender_mac,
                sender_ip,
                target_ip,
            } => {
                drop(frame);
                arp(op, sender_mac, sender_ip, target_ip);
            }
            Kind::Udp(d) => retime |= udp(d, frame),
            Kind::Ping { dst, .. } => ping(dst, frame),
            // (a fragment, a bad checksum, IPv6, another protocol: nobody's)
            Kind::BadTcp | Kind::Other => {}
        }
    }
    if tcp {
        tcp::pump_feed();
        tcp::flush();
    }
    retime
}

/// Runs the station's network for good: the received frames, the link's state, the DHCP
/// client's timers.
pub async fn run(mut iface: radio::Interface) -> ! {
    let mac = iface.mac_address();
    with(|n| {
        n.mac = mac;
        // (the transaction ids: the MAC address and the time differ from board to board and
        // boot to boot enough for that)
        let seed = u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]]) ^ now_ms() as u32;
        n.dhcp = dhcp::Client::new(mac, seed);
    });
    tcp::set_mac(mac);
    let mut up = false;
    loop {
        let at = with(|n| n.dhcp.poll_at()).map_or(Instant::MAX, Instant::from_millis);
        let ev = select(
            Timer::at(at),
            poll_fn(|cx| {
                let link = Driver::link_state(&mut iface, cx) == LinkState::Up;
                if link != up {
                    return Poll::Ready(Some(link));
                }
                if receive(cx) {
                    return Poll::Ready(None);
                }
                Poll::Pending
            }),
        )
        .await;
        if let Either::Second(Some(now_up)) = ev {
            up = now_up;
            link(up);
        }
        dhcp_poll();
    }
}

/// The address of `host` from the DNS servers of the lease (one lookup at a time). `id`: a
/// random number (the query's id and our port).
pub async fn lookup(host: &str, id: u16) -> Result<Ipv4Addr, dns::Error> {
    static ONE: embassy_sync::mutex::Mutex<CriticalSectionRawMutex, ()> =
        embassy_sync::mutex::Mutex::new(());
    let _one = ONE.lock().await;
    let lease = config().ok_or(dns::Error::NoServer)?;
    let mut q = dns::Lookup::new(host, id, lease.dns())?;
    let port = 49152 + (id & 0x3fff);
    with(|n| n.dns = Some((port, id, None, WakerRegistration::new())));
    // (also when the caller gives up)
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            with(|n| n.dns = None);
        }
    }
    let _done = Done;
    let mut buf = [0u8; UDP_AT + dns::MAX_QUERY];
    loop {
        match q.poll(now_ms(), &mut buf[UDP_AT..]) {
            dns::Step::Send { server, len } => {
                let Some((me, next)) = route(server) else {
                    return Err(dns::Error::NoServer);
                };
                // (no answer to ARP: the next try asks again)
                if let Some(mac) = resolve(next).await {
                    let id = with(|n| {
                        n.ip_id = n.ip_id.wrapping_add(1);
                        (n.ip_id, n.mac)
                    });
                    let len = wire::write_udp(
                        &mut buf,
                        (id.1, mac),
                        (me, port),
                        (server, dns::PORT),
                        len,
                        id.0,
                    );
                    send(&mut buf[..len]);
                }
            }
            dns::Step::Wait(at) => {
                let answer = poll_fn(|cx| {
                    with(|n| match &mut n.dns {
                        Some((.., Some(a), _)) => Poll::Ready(*a),
                        Some((.., task)) => {
                            task.register(cx.waker());
                            Poll::Pending
                        }
                        None => Poll::Ready(Err(dns::Error::TimedOut)),
                    })
                });
                if let Either::Second(a) = select(Timer::at(Instant::from_millis(at)), answer).await
                {
                    return a.map(Ipv4Addr::from);
                }
            }
            dns::Step::Fail(e) => return Err(e),
        }
    }
}
