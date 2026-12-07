//! A crate declaring a packet tunnel provider the way `waterkit_vpn::export!`
//! does: a `waterui_meta_network_extension_packet_tunnel` record naming the
//! provider class and the C symbol that registers it, and that symbol.

const RECORD_NAME: &[u8] = b"waterui_meta_network_extension_packet_tunnel";
const PAYLOAD: &[u8] = b"v1\nFixtureTunnelProvider\nfixture_register_tunnel_provider";
const RECORD_LEN: usize = RECORD_NAME.len() + PAYLOAD.len() + 2;

waterui_meta::dir_static! {
    static PACKET_TUNNEL: [u8; RECORD_LEN] =
        waterui_meta::dir_entry::<RECORD_LEN>(RECORD_NAME, PAYLOAD);
}

/// Registers the provider class; the fixture has none to register.
#[unsafe(no_mangle)]
pub extern "C" fn fixture_register_tunnel_provider() {}
