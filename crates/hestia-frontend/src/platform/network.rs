//! Android network selection for LAN hosts.

use std::net::{IpAddr, ToSocketAddrs};

use hestia_core::stream::{SessionUrl, StreamConfig};
use jni::JNIEnv;
use jni::objects::{JByteArray, JObject, JObjectArray, JValue};

use super::android::with_activity;
use crate::netroute::{self, NetInfo, VpnInfo, VpnPath, VpnRoute};

const TRANSPORT_CELLULAR: i32 = 0;
const TRANSPORT_VPN: i32 = 4;
const NET_CAPABILITY_NOT_METERED: i32 = 11;
const NET_CAPABILITY_NOT_VPN: i32 = 15;
/// `RouteInfo.RTN_THROW`: look the address up in another network's routes.
const RTN_THROW: i32 = 9;
const NETWORK_SIG: &str = "(Landroid/net/Network;)";

fn connectivity_manager<'local>(
    env: &mut JNIEnv<'local>,
    activity: &JObject<'_>,
) -> jni::errors::Result<JObject<'local>> {
    let name = env.new_string("connectivity")?;
    env.call_method(
        activity,
        "getSystemService",
        "(Ljava/lang/String;)Ljava/lang/Object;",
        &[JValue::Object(&name)],
    )?
    .l()
}

/// The network that carries traffic to `target`. With a VPN as the default
/// network, also which way that traffic goes: when it goes past the VPN, the
/// network is the one below it.
fn stream_network<'local>(
    env: &mut JNIEnv<'local>,
    cm: &JObject<'_>,
    target: Option<IpAddr>,
) -> jni::errors::Result<(JObject<'local>, Option<VpnPath>)> {
    let network = default_network(env, cm)?;
    let caps = network_capabilities(env, cm, &network)?;
    if !is_vpn(env, &caps)? {
        return Ok((network, None));
    }
    let Some(target) = target else {
        return Ok((network, Some(VpnPath::Unknown)));
    };
    match path_with_vpn(env, cm, &network, target) {
        Ok((path, below)) => Ok((below.unwrap_or(network), Some(path))),
        Err(e) => {
            // Any call below fails while an exception is pending.
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            log::warn!("could not tell whether the VPN carries the host: {e}");
            Ok((network, Some(VpnPath::Unknown)))
        }
    }
}

fn path_with_vpn<'local>(
    env: &mut JNIEnv<'local>,
    cm: &JObject<'_>,
    vpn: &JObject<'_>,
    target: IpAddr,
) -> jni::errors::Result<(VpnPath, Option<JObject<'local>>)> {
    let link = link_properties(env, cm, vpn)?;
    if link.is_null() {
        return Ok((VpnPath::Unknown, None));
    }
    let info = VpnInfo {
        addresses: link_addresses(env, &link)?.into_iter().map(|(ip, _)| ip).collect(),
        routes: vpn_routes(env, &link)?,
    };
    let (networks, mut handles) = physical_networks(env, cm, vpn)?;
    let source = netroute::source_address(target)
        .inspect_err(|e| log::debug!("no route to the host with the VPN on: {e}"))
        .ok();
    let path = netroute::vpn_path(target, source, &info, &networks);
    log::debug!("route to {target} from {source:?}: {}", path.label());
    let below = match path {
        VpnPath::PastLocal(i) | VpnPath::PastMobile(i) => Some(handles.swap_remove(i)),
        VpnPath::Through | VpnPath::Unknown => None,
    };
    Ok((path, below))
}

fn default_network<'local>(env: &mut JNIEnv<'local>, cm: &JObject<'_>) -> jni::errors::Result<JObject<'local>> {
    // Honor an explicit Wi-Fi binding even when the default is cellular.
    let network = env
        .call_method(cm, "getBoundNetworkForProcess", "()Landroid/net/Network;", &[])?
        .l()?;
    if network.is_null() {
        env.call_method(cm, "getActiveNetwork", "()Landroid/net/Network;", &[])?
            .l()
    } else {
        Ok(network)
    }
}

fn network_capabilities<'local>(
    env: &mut JNIEnv<'local>,
    cm: &JObject<'_>,
    network: &JObject<'_>,
) -> jni::errors::Result<JObject<'local>> {
    if network.is_null() {
        return Ok(JObject::null());
    }
    env.call_method(
        cm,
        "getNetworkCapabilities",
        format!("{NETWORK_SIG}Landroid/net/NetworkCapabilities;"),
        &[JValue::Object(network)],
    )?
    .l()
}

fn is_vpn(env: &mut JNIEnv<'_>, caps: &JObject<'_>) -> jni::errors::Result<bool> {
    Ok(!caps.is_null()
        && (env
            .call_method(caps, "hasTransport", "(I)Z", &[JValue::Int(TRANSPORT_VPN)])?
            .z()?
            || !env
                .call_method(caps, "hasCapability", "(I)Z", &[JValue::Int(NET_CAPABILITY_NOT_VPN)])?
                .z()?))
}

fn link_properties<'local>(
    env: &mut JNIEnv<'local>,
    cm: &JObject<'_>,
    network: &JObject<'_>,
) -> jni::errors::Result<JObject<'local>> {
    env.call_method(
        cm,
        "getLinkProperties",
        format!("{NETWORK_SIG}Landroid/net/LinkProperties;"),
        &[JValue::Object(network)],
    )?
    .l()
}

fn sdk(env: &mut JNIEnv<'_>) -> jni::errors::Result<i32> {
    env.get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?.i()
}

/// The address and prefix length of a `LinkAddress` or `IpPrefix`.
fn address_and_prefix(env: &mut JNIEnv<'_>, object: &JObject<'_>) -> jni::errors::Result<Option<(IpAddr, u8)>> {
    let inet = env
        .call_method(object, "getAddress", "()Ljava/net/InetAddress;", &[])?
        .l()?;
    let prefix = env.call_method(object, "getPrefixLength", "()I", &[])?.i()?;
    let raw = JByteArray::from(env.call_method(&inet, "getAddress", "()[B", &[])?.l()?);
    let ip = netroute::ip_from_bytes(&env.convert_byte_array(&raw)?);
    env.delete_local_ref(raw)?;
    env.delete_local_ref(inet)?;
    Ok(ip.map(|ip| (ip, prefix.clamp(0, 128) as u8)))
}

fn link_addresses(env: &mut JNIEnv<'_>, link: &JObject<'_>) -> jni::errors::Result<Vec<(IpAddr, u8)>> {
    let list = env
        .call_method(link, "getLinkAddresses", "()Ljava/util/List;", &[])?
        .l()?;
    let mut addresses = Vec::new();
    for i in 0..env.call_method(&list, "size", "()I", &[])?.i()? {
        let address = env
            .call_method(&list, "get", "(I)Ljava/lang/Object;", &[JValue::Int(i)])?
            .l()?;
        addresses.extend(address_and_prefix(env, &address)?);
        env.delete_local_ref(address)?;
    }
    Ok(addresses)
}

fn vpn_routes(env: &mut JNIEnv<'_>, link: &JObject<'_>) -> jni::errors::Result<Vec<VpnRoute>> {
    // Before Android 13 a VPN can't exclude addresses, and a route's type
    // isn't public.
    let typed = sdk(env)? >= 33;
    let list = env.call_method(link, "getRoutes", "()Ljava/util/List;", &[])?.l()?;
    let mut routes = Vec::new();
    for i in 0..env.call_method(&list, "size", "()I", &[])?.i()? {
        let route = env
            .call_method(&list, "get", "(I)Ljava/lang/Object;", &[JValue::Int(i)])?
            .l()?;
        let destination = env
            .call_method(&route, "getDestination", "()Landroid/net/IpPrefix;", &[])?
            .l()?;
        let excluded = typed && env.call_method(&route, "getType", "()I", &[])?.i()? == RTN_THROW;
        routes.extend(address_and_prefix(env, &destination)?.map(|(net, prefix)| VpnRoute { net, prefix, excluded }));
        env.delete_local_ref(destination)?;
        env.delete_local_ref(route)?;
    }
    Ok(routes)
}

/// The connected networks other than VPNs, with their `Network` objects.
fn physical_networks<'local>(
    env: &mut JNIEnv<'local>,
    cm: &JObject<'_>,
    active: &JObject<'_>,
) -> jni::errors::Result<(Vec<NetInfo>, Vec<JObject<'local>>)> {
    let all = JObjectArray::from(
        env.call_method(cm, "getAllNetworks", "()[Landroid/net/Network;", &[])?
            .l()?,
    );
    let mut infos = Vec::new();
    let mut handles = Vec::new();
    for i in 0..env.get_array_length(&all)? {
        let net = env.get_object_array_element(&all, i)?;
        let caps = network_capabilities(env, cm, &net)?;
        let link = link_properties(env, cm, &net)?;
        if caps.is_null() || link.is_null() || is_vpn(env, &caps)? {
            continue;
        }
        let cellular = env
            .call_method(&caps, "hasTransport", "(I)Z", &[JValue::Int(TRANSPORT_CELLULAR)])?
            .z()?;
        let is_active = !active.is_null()
            && env
                .call_method(&net, "equals", "(Ljava/lang/Object;)Z", &[JValue::Object(active)])?
                .z()?;
        infos.push(NetInfo {
            local_transport: !cellular,
            active: is_active,
            addresses: link_addresses(env, &link)?,
        });
        handles.push(net);
    }
    Ok((infos, handles))
}

/// Compare the RTSP destination with the network's DNS64 synthesis prefix.
fn uses_nat64(
    env: &mut JNIEnv<'_>,
    cm: &JObject<'_>,
    network: &JObject<'_>,
    url: &SessionUrl,
) -> jni::errors::Result<bool> {
    if network.is_null() || sdk(env)? < 30 {
        return Ok(false);
    }
    let link = link_properties(env, cm, network)?;
    if link.is_null() {
        return Ok(false);
    }
    let prefix = env
        .call_method(&link, "getNat64Prefix", "()Landroid/net/IpPrefix;", &[])?
        .l()?;
    if prefix.is_null() {
        return Ok(false);
    }
    let target = url.host.parse::<IpAddr>().ok().or_else(|| {
        (url.host.as_str(), url.port)
            .to_socket_addrs()
            .ok()?
            .next()
            .map(|a| a.ip())
    });
    let Some(IpAddr::V6(target)) = target else {
        return Ok(false);
    };
    let octets = env.byte_array_from_slice(&target.octets())?;
    let address = env
        .call_static_method(
            "java/net/InetAddress",
            "getByAddress",
            "([B)Ljava/net/InetAddress;",
            &[JValue::Object(&octets)],
        )?
        .l()?;
    env.call_method(
        &prefix,
        "contains",
        "(Ljava/net/InetAddress;)Z",
        &[JValue::Object(&address)],
    )?
    .z()
}

/// Whether the network that carries traffic to `target` is metered.
pub(crate) fn stream_network_metered(target: Option<IpAddr>) -> Option<bool> {
    let mut metered = None;
    if let Err(e) = with_activity(|env, activity| {
        let cm = connectivity_manager(env, activity)?;
        let (network, _) = stream_network(env, &cm, target)?;
        let caps = network_capabilities(env, &cm, &network)?;
        if !caps.is_null() {
            metered = Some(
                !env.call_method(
                    &caps,
                    "hasCapability",
                    "(I)Z",
                    &[JValue::Int(NET_CAPABILITY_NOT_METERED)],
                )?
                .z()?,
            );
        }
        Ok(())
    }) {
        log::debug!("could not check Android network metering: {e}");
    }
    metered
}

/// Use WAN packet size and QoS on cellular and NAT64 paths, and on Android
/// VPNs when they carry the stream. Also returns the route, for the report.
pub(crate) fn configure_stream_network(mut config: StreamConfig) -> (StreamConfig, &'static str) {
    let mut remote = false;
    let mut route = "unknown";
    let result = with_activity(|env, activity| {
        let cm = connectivity_manager(env, activity)?;
        // A name could resolve to another address when the stream connects.
        let target = config.session_url.host.parse::<IpAddr>().ok();
        let (network, path) = stream_network(env, &cm, target)?;
        let caps = network_capabilities(env, &cm, &network)?;
        if !caps.is_null() {
            let cellular = env
                .call_method(&caps, "hasTransport", "(I)Z", &[JValue::Int(TRANSPORT_CELLULAR)])?
                .z()?;
            remote = cellular || is_vpn(env, &caps)?;
            route = match path {
                Some(path) => path.label(),
                None if cellular => "mobile data",
                None => "Wi-Fi or Ethernet, no VPN for this app",
            };
        }
        if !remote {
            remote = uses_nat64(env, &cm, &network, &config.session_url)?;
        }
        Ok(())
    });
    if let Err(e) = result {
        log::debug!("could not determine Android stream network: {e}");
    } else {
        log::info!("stream route: {route}");
        if remote && !config.streaming_remotely {
            config.streaming_remotely = true;
            config.packet_size = StreamConfig::WAN_PACKET_SIZE;
            log::info!(
                "Android stream uses cellular, VPN or NAT64; using WAN packet size {}",
                config.packet_size
            );
        }
    }
    (config, route)
}

/// Called before each connection to a host (see [`crate::netroute`]): binds
/// the app to the Wi-Fi/Ethernet network that holds a LAN address when that
/// network isn't Android's default (Wi-Fi without internet → mobile data is
/// the default and LAN connections would time out). Checked at most every
/// few seconds per address.
pub fn route_for(addr: &std::net::SocketAddr) {
    use std::net::IpAddr;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    static LAST: Mutex<Option<(IpAddr, Instant)>> = Mutex::new(None);
    let ip = addr.ip();
    {
        let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((prev, at)) = *last
            && prev == ip
            && at.elapsed() < Duration::from_secs(10)
        {
            return;
        }
        *last = Some((ip, Instant::now()));
    }
    if let Err(e) = apply_route(ip) {
        log::warn!("choosing the network for {ip} failed: {e}");
    }
}

fn apply_route(ip: std::net::IpAddr) -> Result<(), String> {
    with_activity(|env, activity| {
        let cm = connectivity_manager(env, activity)?;
        let active = env
            .call_method(&cm, "getActiveNetwork", "()Landroid/net/Network;", &[])?
            .l()?;
        let active_caps = network_capabilities(env, &cm, &active)?;
        let default_is_vpn = is_vpn(env, &active_caps)?;
        let (infos, handles) = if default_is_vpn {
            Default::default()
        } else {
            physical_networks(env, &cm, &active)?
        };

        let null = JObject::null();
        let choice = netroute::choose(ip, &infos, default_is_vpn);
        let target = choice.map_or(&null, |i| &handles[i]);
        let bound = env
            .call_method(&cm, "getBoundNetworkForProcess", "()Landroid/net/Network;", &[])?
            .l()?;
        let unchanged = match (bound.is_null(), target.is_null()) {
            (true, true) => true,
            (false, false) => env
                .call_method(&bound, "equals", "(Ljava/lang/Object;)Z", &[JValue::Object(target)])?
                .z()?,
            _ => false,
        };
        if !unchanged {
            let ok = env
                .call_method(
                    &cm,
                    "bindProcessToNetwork",
                    format!("{NETWORK_SIG}Z"),
                    &[JValue::Object(target)],
                )?
                .z()?;
            match choice {
                Some(i) => log::info!(
                    "{ip} is on a local network that isn't Android's default (Wi-Fi without internet?); \
                     routing the app through it ({:?}): {}",
                    infos[i].addresses,
                    if ok { "ok" } else { "refused" }
                ),
                None if ok => log::info!("routing back through Android's default network for {ip}"),
                None => log::warn!("Android refused to clear the process network binding for {ip}"),
            }
            if !ok {
                return Ok(());
            }
        }
        if default_is_vpn && netroute::is_local(ip) {
            log::debug!("leaving routing for {ip} to Android's default VPN");
        }
        Ok(())
    })
}
