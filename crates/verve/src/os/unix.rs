//! What `os` asks of a Unix system through its C library: its name and version, the load, the
//! user's numbers, the network's interfaces.

use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// A C string field the system filled, up to its NUL.
fn text(field: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = field
        .iter()
        .take_while(|byte| **byte != 0)
        .map(|byte| *byte as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The kernel's release and version, as `uname -r` and `uname -v` have them.
pub(super) fn kernel() -> Option<(String, String)> {
    // SAFETY: an all-zero `utsname` is a valid value for the call to fill.
    let mut names: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: `names` is the struct the call fills with NUL-terminated texts.
    (unsafe { libc::uname(&mut names) } == 0).then(|| (text(&names.release), text(&names.version)))
}

pub(super) fn hostname() -> Option<String> {
    let mut name = [0; 256];
    // SAFETY: the call writes at most as many bytes as it is told there are, the last of which
    // stays the NUL it was.
    let asked = unsafe { libc::gethostname(name.as_mut_ptr(), name.len() - 1) };
    Some(text(&name)).filter(|name| asked == 0 && !name.is_empty())
}

/// The load averages of the last 1, 5 and 15 minutes.
pub(super) fn load() -> [f64; 3] {
    let mut load = [0.; 3];
    // SAFETY: `load` has the three places the call is told of.
    let got = unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    if got == 3 { load } else { [0.; 3] }
}

/// The numbers of the user, the effective user, the group and the effective group.
pub(crate) fn ids() -> [u32; 4] {
    // SAFETY: none of the calls takes anything or fails.
    unsafe {
        [
            libc::getuid(),
            libc::geteuid(),
            libc::getgid(),
            libc::getegid(),
        ]
    }
}

/// The groups the user is in.
pub(crate) fn groups() -> Vec<u32> {
    // SAFETY: a size of 0 asks how many there are, and the second call is told how many places
    // there are to write to.
    unsafe {
        let count = libc::getgroups(0, std::ptr::null_mut());
        let mut groups = vec![0; usize::try_from(count).unwrap_or(0)];
        let got = libc::getgroups(groups.len() as i32, groups.as_mut_ptr());
        groups.truncate(usize::try_from(got).unwrap_or(0));
        groups
    }
}

/// One address of an interface.
pub(super) struct Address {
    pub interface: String,
    pub address: IpAddr,
    pub netmask: IpAddr,
    pub mac: [u8; 6],
    pub internal: bool,
    pub scope: u32,
}

impl Address {
    /// How many leading bits of the address are the network's.
    pub(super) fn prefix(&self) -> u32 {
        match self.netmask {
            IpAddr::V4(mask) => u32::from(mask).leading_ones(),
            IpAddr::V6(mask) => u128::from(mask).leading_ones(),
        }
    }
}

/// The address `at` points to and its scope, or `None` for another family than IP's.
///
/// # Safety
///
/// `at` is null or points to a socket address as long as its family says.
unsafe fn ip_of(at: *const libc::sockaddr) -> Option<(IpAddr, u32)> {
    // SAFETY: as the caller promises; each family is read as the struct it has.
    unsafe {
        match i32::from(at.as_ref()?.sa_family) {
            libc::AF_INET => {
                let address = &*at.cast::<libc::sockaddr_in>();
                let bits = u32::from_be(address.sin_addr.s_addr);
                Some((Ipv4Addr::from(bits).into(), 0))
            }
            libc::AF_INET6 => {
                let address = &*at.cast::<libc::sockaddr_in6>();
                let ip = Ipv6Addr::from(address.sin6_addr.s6_addr);
                Some((ip.into(), address.sin6_scope_id))
            }
            _ => None,
        }
    }
}

/// The hardware address `at` holds, when it is a link's.
///
/// # Safety
///
/// As [`ip_of`].
unsafe fn mac_of(at: *const libc::sockaddr) -> Option<[u8; 6]> {
    // SAFETY: as the caller promises.
    let family = i32::from(unsafe { at.as_ref()? }.sa_family);
    #[cfg(target_os = "macos")]
    {
        if family != libc::AF_LINK {
            return None;
        }
        // SAFETY: a link's address holds the interface's name and then its hardware address, which
        // together may run past the struct's own field, so they are read from the raw address.
        unsafe {
            let link = at.cast::<libc::sockaddr_dl>();
            if (*link).sdl_alen != 6 {
                return None;
            }
            let data = std::ptr::addr_of!((*link).sdl_data).cast::<u8>();
            Some(data.add((*link).sdl_nlen.into()).cast::<[u8; 6]>().read())
        }
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: a packet address is a `sockaddr_ll`.
        (family == libc::AF_PACKET).then(|| unsafe {
            let link = &*at.cast::<libc::sockaddr_ll>();
            let mut mac = [0; 6];
            mac.copy_from_slice(&link.sll_addr[..6]);
            mac
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = family;
        None
    }
}

/// The addresses of the interfaces that are up, in the system's order.
pub(super) fn addresses() -> Vec<Address> {
    let mut first = std::ptr::null_mut();
    // SAFETY: the call writes the head of a list that `freeifaddrs` below gives back.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return Vec::new();
    }
    let (mut found, mut links) = (Vec::new(), Vec::new());
    let mut next = first;
    // SAFETY: every entry of the list, its name and its addresses live until `freeifaddrs`.
    unsafe {
        while let Some(entry) = next.as_ref() {
            next = entry.ifa_next;
            let interface = CStr::from_ptr(entry.ifa_name).to_string_lossy();
            if let Some(mac) = mac_of(entry.ifa_addr) {
                links.push((interface.into_owned(), mac));
                continue;
            }
            let flags = entry.ifa_flags as i32;
            let up = libc::IFF_UP | libc::IFF_RUNNING;
            if flags & up != up {
                continue;
            }
            let Some((address, scope)) = ip_of(entry.ifa_addr) else {
                continue;
            };
            let netmask = netmask_of(entry.ifa_netmask, address);
            found.push(Address {
                interface: interface.into_owned(),
                address,
                netmask,
                mac: [0; 6],
                internal: flags & libc::IFF_LOOPBACK != 0,
                scope,
            });
        }
        libc::freeifaddrs(first);
    }
    for address in &mut found {
        if let Some((_, mac)) = links.iter().find(|(name, _)| *name == address.interface) {
            address.mac = *mac;
        }
    }
    found
}

/// The netmask `at` points to. The BSDs may leave its family out, so it is read as `address`'s.
///
/// # Safety
///
/// `at` is null or points to a netmask of `address`'s family.
unsafe fn netmask_of(at: *const libc::sockaddr, address: IpAddr) -> IpAddr {
    // SAFETY: as the caller promises.
    let mask = unsafe {
        match address {
            IpAddr::V4(_) => (at.cast::<libc::sockaddr_in>().as_ref())
                .map(|mask| Ipv4Addr::from(u32::from_be(mask.sin_addr.s_addr)).into()),
            IpAddr::V6(_) => (at.cast::<libc::sockaddr_in6>().as_ref())
                .map(|mask| Ipv6Addr::from(mask.sin6_addr.s6_addr).into()),
        }
    };
    mask.unwrap_or(match address {
        IpAddr::V4(_) => Ipv4Addr::BROADCAST.into(),
        IpAddr::V6(_) => Ipv6Addr::from(u128::MAX).into(),
    })
}
