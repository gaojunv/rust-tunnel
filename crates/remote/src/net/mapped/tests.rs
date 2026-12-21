use super::*;

fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}

// ---- SSDP ----

#[test]
fn ssdp_candidate_filter_excludes_non_unicast_addresses() {
    assert!(is_ssdp_candidate(Ipv4Addr::new(192, 168, 31, 190)));
    assert!(is_ssdp_candidate(Ipv4Addr::new(10, 0, 0, 5)));
    assert!(!is_ssdp_candidate(Ipv4Addr::LOCALHOST));
    assert!(!is_ssdp_candidate(Ipv4Addr::LOCALHOST));
    assert!(!is_ssdp_candidate(Ipv4Addr::UNSPECIFIED));
    assert!(!is_ssdp_candidate(Ipv4Addr::new(169, 254, 1, 2)));
    assert!(!is_ssdp_candidate(Ipv4Addr::new(239, 255, 255, 250)));
    assert!(!is_ssdp_candidate(Ipv4Addr::BROADCAST));
}

#[test]
fn ssdp_local_addrs_never_include_loopback() {
    for ip in ssdp_local_ipv4_addrs() {
        assert!(is_ssdp_candidate(ip), "SSDP 候选不应包含 {ip}");
    }
}

#[tokio::test]
#[ignore = "需要本机有支持 UPnP/PCP 的真实网关（真机排查用）"]
async fn real_gateway_mapping_roundtrip() {
    let local_port = 45678;
    let mapped = map_udp_port(local_port, Duration::from_millis(3000)).await;
    println!("mapped = {mapped:?}");
    let mapped = mapped.expect("本机网关应能通过 SSDP + UPnP/PCP 拿到映射");
    assert_eq!(mapped.local_port, local_port);
    mapped.release().await;
}

#[test]
fn ssdp_location_case_insensitive_and_crlf() {
    let response = concat!(
        "HTTP/1.1 200 OK\r\n",
        "CACHE-CONTROL: max-age=1800\r\n",
        "location: http://192.168.1.1:5000/rootDesc.xml\r\n",
        "SERVER: Linux/3.14 UPnP/1.0 MiniUPnPd/1.2\r\n",
        "\r\n"
    );
    let (addr, location) = parse_ssdp_response(response, v4(192, 168, 1, 1)).unwrap();
    assert_eq!(
        addr,
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 1), 5000))
    );
    assert_eq!(location, "http://192.168.1.1:5000/rootDesc.xml");
}

#[test]
fn ssdp_location_lf_only_and_default_port() {
    let response = "HTTP/1.1 200 OK\nLOCATION: http://10.0.0.1/desc.xml\nST: upnp:rootdevice\n";
    let (addr, location) = parse_ssdp_response(response, v4(10, 0, 0, 1)).unwrap();
    assert_eq!(addr.port(), 80);
    assert_eq!(addr.ip(), v4(10, 0, 0, 1));
    assert_eq!(location, "http://10.0.0.1/desc.xml");
}

#[test]
fn ssdp_hostname_location_falls_back_to_source_ip() {
    let response = "HTTP/1.1 200 OK\r\nLOCATION: http://router.local:1780/desc.xml\r\n\r\n";
    let (addr, location) = parse_ssdp_response(response, v4(192, 168, 50, 1)).unwrap();
    assert_eq!(
        addr,
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 50, 1), 1780))
    );
    assert_eq!(location, "http://router.local:1780/desc.xml");
}

#[test]
fn ssdp_missing_or_invalid_location_is_none() {
    let source = v4(192, 168, 1, 1);
    assert!(
        parse_ssdp_response("HTTP/1.1 200 OK\r\nST: upnp:rootdevice\r\n\r\n", source).is_none()
    );
    assert!(parse_ssdp_response(
        "HTTP/1.1 200 OK\r\nLOCATION: ftp://192.168.1.1/desc.xml\r\n",
        source
    )
    .is_none());
    assert!(parse_ssdp_response("garbage", source).is_none());
}

// ---- URL 解析 ----

#[test]
fn parse_http_url_basic_variants() {
    let parsed = parse_http_url("http://192.168.1.1:5000/ctl/IPConn").unwrap();
    assert_eq!(parsed.host, "192.168.1.1");
    assert_eq!(parsed.port, 5000);
    assert_eq!(parsed.path, "/ctl/IPConn");

    let default_port = parse_http_url("HTTP://192.168.1.1/desc.xml").unwrap();
    assert_eq!(default_port.port, 80);
    assert_eq!(default_port.path, "/desc.xml");

    let no_path = parse_http_url("http://192.168.1.1:80").unwrap();
    assert_eq!(no_path.path, "/");

    let v6 = parse_http_url("http://[fe80::1]:8080/x").unwrap();
    assert_eq!(v6.host, "fe80::1");
    assert_eq!(v6.port, 8080);
    assert_eq!(
        v6.socket_addr(None),
        Some(SocketAddr::new("fe80::1".parse::<IpAddr>().unwrap(), 8080))
    );

    assert!(parse_http_url("https://192.168.1.1/desc.xml").is_none());
    assert!(parse_http_url("http:///desc.xml").is_none());
    assert!(parse_http_url("http://192.168.1.1:99999/x").is_none());
    assert!(parse_http_url("").is_none());
}

#[test]
fn resolve_url_handles_relative_root_and_absolute() {
    let base = "http://192.168.1.1:49152/upnp/desc.xml";
    assert_eq!(
        resolve_url(base, "ctl/IPConn").as_deref(),
        Some("http://192.168.1.1:49152/upnp/ctl/IPConn")
    );
    assert_eq!(
        resolve_url(base, "/ctl/IPConn").as_deref(),
        Some("http://192.168.1.1:49152/ctl/IPConn")
    );
    assert_eq!(
        resolve_url(base, "http://10.0.0.2:5000/ctl").as_deref(),
        Some("http://10.0.0.2:5000/ctl")
    );
    assert_eq!(
        resolve_url("http://192.168.1.1:5000", "ctl/IPConn").as_deref(),
        Some("http://192.168.1.1:5000/ctl/IPConn")
    );
    assert_eq!(
        resolve_url("http://192.168.1.1:5000/", "ctl/IPConn").as_deref(),
        Some("http://192.168.1.1:5000/ctl/IPConn")
    );
    assert_eq!(
        resolve_url(base, "//cdn/ctl").as_deref(),
        Some("http://cdn/ctl")
    );
    assert!(resolve_url(base, "   ").is_none());
}

// ---- IGD 描述 XML ----

fn igd_xml(url_base: Option<&str>, services: &[(&str, &str)]) -> String {
    let mut xml =
        String::from(r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0">"#);
    if let Some(base) = url_base {
        xml.push_str("<URLBase>");
        xml.push_str(base);
        xml.push_str("</URLBase>");
    }
    xml.push_str("<device><deviceList><device><serviceList>");
    for (service_type, control_url) in services {
        xml.push_str("<service><serviceType>");
        xml.push_str(service_type);
        xml.push_str("</serviceType><serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId><controlURL>");
        xml.push_str(control_url);
        xml.push_str("</controlURL></service>");
    }
    xml.push_str("</serviceList></device></deviceList></device></root>");
    xml
}

#[test]
fn igd_xml_with_url_base_resolves_root_relative_control_url() {
    let xml = igd_xml(
        Some("http://192.168.1.1:5000/"),
        &[(
            "urn:schemas-upnp-org:service:WANIPConnection:1",
            "/ctl/IPConn",
        )],
    );
    let target =
        parse_igd_description(&xml, "http://192.168.1.1:49152/rootDesc.xml", None).unwrap();
    assert_eq!(
        target.service_type,
        "urn:schemas-upnp-org:service:WANIPConnection:1"
    );
    assert_eq!(target.control_url, "http://192.168.1.1:5000/ctl/IPConn");
    assert_eq!(
        target.addr,
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 1), 5000))
    );
}

#[test]
fn igd_xml_without_url_base_uses_location_as_base() {
    let xml = igd_xml(
        None,
        &[(
            "urn:schemas-upnp-org:service:WANIPConnection:1",
            "ctl/IPConn",
        )],
    );
    let location = "http://192.168.1.1:49152/upnp/desc.xml";
    let target = parse_igd_description(&xml, location, None).unwrap();
    assert_eq!(
        target.control_url,
        "http://192.168.1.1:49152/upnp/ctl/IPConn"
    );
    assert_eq!(target.addr.port(), 49152);
}

#[test]
fn igd_xml_supports_wan_ppp_connection() {
    let xml = igd_xml(
        Some("http://192.168.0.1:80/"),
        &[(
            "urn:schemas-upnp-org:service:WANPPPConnection:1",
            "/ctl/PPPConn",
        )],
    );
    let target = parse_igd_description(&xml, "http://192.168.0.1:80/desc.xml", None).unwrap();
    assert_eq!(
        target.service_type,
        "urn:schemas-upnp-org:service:WANPPPConnection:1"
    );
    assert_eq!(target.control_url, "http://192.168.0.1:80/ctl/PPPConn");
}

#[test]
fn igd_xml_prefers_wanip_connection_over_wanppp() {
    let xml = igd_xml(
        None,
        &[
            (
                "urn:schemas-upnp-org:service:WANPPPConnection:1",
                "/ctl/PPP",
            ),
            ("urn:schemas-upnp-org:service:WANIPConnection:2", "/ctl/IP"),
        ],
    );
    let target =
        parse_igd_description(&xml, "http://192.168.1.1:49152/desc.xml", None).unwrap();
    assert_eq!(
        target.service_type,
        "urn:schemas-upnp-org:service:WANIPConnection:2"
    );
    assert_eq!(target.control_url, "http://192.168.1.1:49152/ctl/IP");
}

#[test]
fn igd_xml_ignores_unrelated_services_and_absolute_control_url() {
    let xml = igd_xml(
        None,
        &[
            (
                "urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1",
                "/ctl/Common",
            ),
            (
                "urn:schemas-upnp-org:service:Layer3Forwarding:1",
                "/ctl/L3F",
            ),
        ],
    );
    assert!(parse_igd_description(&xml, "http://192.168.1.1:49152/desc.xml", None).is_none());

    let absolute = igd_xml(
        Some("not-a-url"),
        &[(
            "urn:schemas-upnp-org:service:WANIPConnection:1",
            "http://10.0.0.2:5000/ctl/IPConn",
        )],
    );
    let target =
        parse_igd_description(&absolute, "http://192.168.1.1:49152/desc.xml", None).unwrap();
    assert_eq!(target.control_url, "http://10.0.0.2:5000/ctl/IPConn");
    assert_eq!(
        target.addr,
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 5000))
    );
}

#[test]
fn igd_xml_control_url_whitespace_and_hostname_location() {
    let xml = concat!(
        "<root><device><serviceList><service>",
        "<serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>",
        "<controlURL>\n  /ctl/IPConn\n</controlURL>",
        "</service></serviceList></device></root>"
    );
    let fallback = v4(192, 168, 1, 1);
    let target =
        parse_igd_description(xml, "http://router.local:49152/desc.xml", Some(fallback))
            .unwrap();
    assert_eq!(
        target.addr,
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 1), 49152))
    );
    assert_eq!(target.control_url, "http://router.local:49152/ctl/IPConn");
}

// ---- GetExternalIPAddress ----

#[test]
fn external_ip_from_soap_response() {
    let body = concat!(
        r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">"#,
        r#"<s:Body><u:GetExternalIPAddressResponse xmlns:u="urn:schemas-upnp-org:service:WANIPConnection:1">"#,
        "<NewExternalIPAddress>203.0.113.5</NewExternalIPAddress>",
        "</u:GetExternalIPAddressResponse></s:Body></s:Envelope>"
    );
    assert_eq!(parse_external_ip_response(body), Some(v4(203, 0, 113, 5)));
}

#[test]
fn external_ip_response_rejects_fault_empty_and_unspecified() {
    let fault = "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>501</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
    assert!(parse_external_ip_response(fault).is_none());
    assert!(
        parse_external_ip_response("<NewExternalIPAddress></NewExternalIPAddress>").is_none()
    );
    assert!(
        parse_external_ip_response("<NewExternalIPAddress>0.0.0.0</NewExternalIPAddress>")
            .is_none()
    );
    assert!(parse_external_ip_response(
        "<NewExternalIPAddress>not-an-ip</NewExternalIPAddress>"
    )
    .is_none());
    assert!(parse_external_ip_response("").is_none());
}

// ---- AddPortMapping 成功判定 ----

#[test]
fn add_port_mapping_success_rules() {
    let ok_empty_response = r#"<s:Envelope><s:Body><u:AddPortMappingResponse xmlns:u="urn:schemas-upnp-org:service:WANIPConnection:1"/></s:Body></s:Envelope>"#;
    assert!(add_port_mapping_succeeded(200, ok_empty_response));
    assert!(add_port_mapping_succeeded(200, ""));
    assert!(add_port_mapping_succeeded(
        200,
        "<NewPortMappingDescription>rust-tunnel-p2p</NewPortMappingDescription>"
    ));

    let fault = "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>718</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
    assert!(!add_port_mapping_succeeded(200, fault));
    assert!(!add_port_mapping_succeeded(500, fault));
    assert!(!add_port_mapping_succeeded(404, ""));
    assert!(!add_port_mapping_succeeded(
        200,
        "<s:Fault><errorCode>725</errorCode></s:Fault>"
    ));
}

#[test]
fn add_port_mapping_args_contains_expected_fields() {
    let args = build_add_port_mapping_args(Ipv4Addr::new(192, 168, 1, 23), 45678);
    assert!(args.contains("<NewExternalPort>45678</NewExternalPort>"));
    assert!(args.contains("<NewInternalPort>45678</NewInternalPort>"));
    assert!(args.contains("<NewProtocol>UDP</NewProtocol>"));
    assert!(args.contains("<NewInternalClient>192.168.1.23</NewInternalClient>"));
    assert!(args.contains("<NewEnabled>1</NewEnabled>"));
    assert!(
        args.contains("<NewPortMappingDescription>rust-tunnel-p2p</NewPortMappingDescription>")
    );
    assert!(args.contains("<NewLeaseDuration>3600</NewLeaseDuration>"));
    assert!(args.contains("<NewRemoteHost></NewRemoteHost>"));
}

// ---- NAT-PMP ----

#[test]
fn natpmp_request_encoding() {
    // 8080 = 0x1F90, 3600 = 0x0E10
    let request = encode_natpmp_request(NATPMP_OP_UDP, 8080, 8080, 3600);
    assert_eq!(
        request,
        [0, 1, 0, 0, 0x1F, 0x90, 0x1F, 0x90, 0x00, 0x00, 0x0E, 0x10]
    );

    let tcp = encode_natpmp_request(2, 0x0102, 0x0304, 60);
    assert_eq!(tcp, [0, 2, 0, 0, 0x01, 0x02, 0x03, 0x04, 0, 0, 0, 60]);

    assert_eq!(encode_natpmp_external_address_request(), [0, 0]);
}

#[test]
fn natpmp_external_address_response() {
    let reply = [0u8, 128, 0, 0, 0, 0, 0, 1, 203, 0, 113, 9];
    assert_eq!(
        parse_natpmp_external_address(&reply),
        Some(Ipv4Addr::new(203, 0, 113, 9))
    );

    // 非 0 结果码（UNSUPP_VERSION = 1）→ 失败
    let mut failed = reply;
    failed[3] = 1;
    assert!(parse_natpmp_external_address(&failed).is_none());
    // 版本 / opcode 不对
    let mut wrong_version = reply;
    wrong_version[0] = 1;
    assert!(parse_natpmp_external_address(&wrong_version).is_none());
    let mut wrong_op = reply;
    wrong_op[1] = 129;
    assert!(parse_natpmp_external_address(&wrong_op).is_none());
    // 0.0.0.0
    let unspecified = [0u8, 128, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
    assert!(parse_natpmp_external_address(&unspecified).is_none());
    // 截断
    assert!(parse_natpmp_external_address(&reply[..11]).is_none());
}

#[test]
fn natpmp_mapping_response() {
    // 8080 = 0x1F90, 40000 = 0x9C40, 3600 = 0x0E10
    let reply = [
        0u8, 129, 0, 0, 0, 0, 0, 1, 0x1F, 0x90, 0x9C, 0x40, 0x00, 0x00, 0x0E, 0x10,
    ];
    let mapping = parse_natpmp_mapping_response(&reply, NATPMP_OP_UDP).unwrap();
    assert_eq!(mapping.internal_port, 8080);
    assert_eq!(mapping.external_port, 40000);
    assert_eq!(mapping.lifetime, Duration::from_secs(3600));

    // 失败结果码（NOT_AUTHORIZED = 2）
    let mut refused = reply;
    refused[3] = 2;
    assert!(parse_natpmp_mapping_response(&refused, NATPMP_OP_UDP).is_none());
    // 外部端口为 0
    let mut zero_port = reply;
    zero_port[10] = 0;
    zero_port[11] = 0;
    assert!(parse_natpmp_mapping_response(&zero_port, NATPMP_OP_UDP).is_none());
    // opcode 非 UDP 映射响应（130 = TCP）
    assert!(parse_natpmp_mapping_response(&reply, 2).is_none());
    // 截断
    assert!(parse_natpmp_mapping_response(&reply[..15], NATPMP_OP_UDP).is_none());
    // 非 0 版本
    let mut wrong_version = reply;
    wrong_version[0] = 1;
    assert!(parse_natpmp_mapping_response(&wrong_version, NATPMP_OP_UDP).is_none());
}

// ---- PCP ----

#[test]
fn pcp_map_request_encoding() {
    let client = Ipv4Addr::new(192, 168, 1, 10);
    let nonce = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let packet = encode_pcp_map_request(client, 8080, 8080, 3600, nonce);
    assert_eq!(packet.len(), 60);
    assert_eq!(&packet[0..4], &[2, 1, 0, 0]);
    assert_eq!(&packet[4..8], &[0, 0, 0x0E, 0x10]);
    assert_eq!(
        &packet[8..24],
        &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 192, 168, 1, 10]
    );
    assert_eq!(&packet[24..36], &nonce);
    assert_eq!(packet[36], 17);
    assert_eq!(&packet[37..40], &[0, 0, 0]);
    assert_eq!(&packet[40..42], &[0x1F, 0x90]);
    assert_eq!(&packet[42..44], &[0x1F, 0x90]);
    assert_eq!(&packet[44..60], &[0u8; 16]);
}

fn pcp_map_response_bytes(
    nonce: [u8; 12],
    external_port: u16,
    external_ip: Ipv4Addr,
) -> Vec<u8> {
    let mut reply = vec![0u8; 60];
    reply[0] = 2;
    reply[1] = 0x81;
    reply[4..8].copy_from_slice(&1800u32.to_be_bytes());
    reply[8..24].copy_from_slice(&v4_mapped_bytes(Ipv4Addr::new(192, 168, 1, 10)));
    reply[24..36].copy_from_slice(&nonce);
    reply[36] = 17;
    reply[40..42].copy_from_slice(&8080u16.to_be_bytes());
    reply[42..44].copy_from_slice(&external_port.to_be_bytes());
    reply[44..60].copy_from_slice(&v4_mapped_bytes(external_ip));
    reply
}

#[test]
fn pcp_map_response_success() {
    let nonce = [7u8; 12];
    let reply = pcp_map_response_bytes(nonce, 40001, Ipv4Addr::new(203, 0, 113, 77));
    let mapping = parse_pcp_map_response(&reply, nonce, 8080).unwrap();
    assert_eq!(mapping.external_ip, Ipv4Addr::new(203, 0, 113, 77));
    assert_eq!(mapping.external_port, 40001);
    assert_eq!(mapping.lifetime, Duration::from_mins(30));

    // IPv4-compatible 形式（::a.b.c.d）也接受
    let mut compat = reply.clone();
    compat[44..56].copy_from_slice(&[0u8; 12]);
    compat[44..60].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 198, 51, 100, 7]);
    let mapping = parse_pcp_map_response(&compat, nonce, 8080).unwrap();
    assert_eq!(mapping.external_ip, Ipv4Addr::new(198, 51, 100, 7));
}

#[test]
fn pcp_map_response_failures() {
    let nonce = [7u8; 12];
    let reply = pcp_map_response_bytes(nonce, 40001, Ipv4Addr::new(203, 0, 113, 77));

    // 非 0 结果码（如 NO_RESOURCES = 4）
    let mut no_resources = reply.clone();
    no_resources[3] = 4;
    assert!(parse_pcp_map_response(&no_resources, nonce, 8080).is_none());
    // nonce 不匹配
    assert!(parse_pcp_map_response(&reply, [8u8; 12], 8080).is_none());
    // 协议不是 UDP
    let mut tcp = reply.clone();
    tcp[36] = 6;
    assert!(parse_pcp_map_response(&tcp, nonce, 8080).is_none());
    // 外部端口为 0
    let mut zero_port = reply.clone();
    zero_port[42] = 0;
    zero_port[43] = 0;
    assert!(parse_pcp_map_response(&zero_port, nonce, 8080).is_none());
    // 内部端口不匹配
    assert!(parse_pcp_map_response(&reply, nonce, 9090).is_none());
    // 不是响应位 / opcode 错误
    let mut request_echo = reply.clone();
    request_echo[1] = 0x01;
    assert!(parse_pcp_map_response(&request_echo, nonce, 8080).is_none());
    // 版本不对
    let mut wrong_version = reply.clone();
    wrong_version[0] = 3;
    assert!(parse_pcp_map_response(&wrong_version, nonce, 8080).is_none());
    // 纯 IPv6 地址（非 v4-mapped / compatible）无法组成 IPv4 候选
    let mut pure_v6 = reply.clone();
    pure_v6[44..60]
        .copy_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    assert!(parse_pcp_map_response(&pure_v6, nonce, 8080).is_none());
    // 0.0.0.0
    let mut unspecified = reply.clone();
    unspecified[44..60].copy_from_slice(&v4_mapped_bytes(Ipv4Addr::UNSPECIFIED));
    assert!(parse_pcp_map_response(&unspecified, nonce, 8080).is_none());
    // 截断
    assert!(parse_pcp_map_response(&reply[..59], nonce, 8080).is_none());
}

// ---- HTTP / 工具函数 ----

#[test]
fn http_status_and_content_length_parsing() {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\ncontent-length: 42\r\n\r\n";
    assert_eq!(parse_status_code(head), Some(200));
    assert_eq!(parse_content_length(head), Some(42));
    assert_eq!(
        parse_status_code("HTTP/1.1 500 Internal Server Error"),
        Some(500)
    );
    assert!(parse_status_code("garbage").is_none());
    assert!(parse_status_code("").is_none());
    assert!(parse_content_length("HTTP/1.1 200 OK").is_none());
    assert_eq!(find_bytes(b"abc\r\n\r\ndef", b"\r\n\r\n"), Some(3));
    assert!(find_bytes(b"abc", b"\r\n\r\n").is_none());
}

#[test]
fn pcp_v4_extraction_helpers() {
    assert_eq!(
        v4_mapped_bytes(Ipv4Addr::new(1, 2, 3, 4)),
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 1, 2, 3, 4]
    );
    let mapped = v4_mapped_bytes(Ipv4Addr::new(203, 0, 113, 9));
    assert_eq!(
        ipv4_from_pcp_bytes(&mapped),
        Some(Ipv4Addr::new(203, 0, 113, 9))
    );
    assert_eq!(ipv4_from_pcp_bytes(&[0u8; 16]), None);
    assert_eq!(ipv4_from_pcp_bytes(&[0xffu8; 16]), None);
}

// ---- 超时路径（不依赖真实网关） ----

#[tokio::test]
async fn zero_timeout_or_zero_port_returns_none() {
    assert_eq!(map_udp_port(40000, Duration::ZERO).await, None);
    assert_eq!(map_udp_port(0, Duration::from_secs(1)).await, None);
}

#[tokio::test]
async fn tiny_timeout_returns_none_without_panic() {
    // 1ms 总预算：远小于任何真实 SSDP/UPnP 往返，只验证总超时生效且不 panic。
    let result = map_udp_port(40000, Duration::from_millis(1)).await;
    assert!(result.is_none());
}

// ---- 退出清理 ----

#[test]
fn delete_port_mapping_args_contains_expected_fields() {
    let args = build_delete_port_mapping_args(45678);
    assert!(args.contains("<NewRemoteHost></NewRemoteHost>"));
    assert!(args.contains("<NewExternalPort>45678</NewExternalPort>"));
    assert!(args.contains("<NewProtocol>UDP</NewProtocol>"));
    assert!(!args.contains("NewLeaseDuration"));
}

#[test]
fn delete_requests_use_zero_lifetime() {
    let natpmp = encode_natpmp_request(NATPMP_OP_UDP, 45678, 0, 0);
    let lifetime = read_u32_be(&natpmp, 8);
    assert_eq!(lifetime, Some(0));
    assert_eq!(read_u16_be(&natpmp, 4), Some(45678));

    let client = Ipv4Addr::new(192, 168, 1, 10);
    let nonce = [9u8; 12];
    let pcp = encode_pcp_map_request(client, 45678, 0, 0, nonce);
    assert_eq!(read_u32_be(&pcp, 4), Some(0));
    assert_eq!(&pcp[24..36], &nonce);
    assert_eq!(read_u16_be(&pcp, 40), Some(45678));
    assert_eq!(read_u16_be(&pcp, 42), Some(0));
}

#[test]
fn cleanup_reply_success_rules() {
    // NAT-PMP：op=129(回 1)、result=0 成功；result 非 0 / op 不符失败。
    let mut natpmp = [0u8; 16];
    natpmp[1] = 129;
    assert!(natpmp_reply_succeeded(&natpmp, NATPMP_OP_UDP));
    let mut refused = natpmp;
    refused[3] = 2;
    assert!(!natpmp_reply_succeeded(&refused, NATPMP_OP_UDP));
    assert!(!natpmp_reply_succeeded(&natpmp, 2));
    assert!(!natpmp_reply_succeeded(&natpmp[..3], NATPMP_OP_UDP));

    // PCP：成功响应 + nonce / 内部端口一致；结果码非 0 或其他 nonce 失败。
    let nonce = [7u8; 12];
    let ok = pcp_map_response_bytes(nonce, 0, Ipv4Addr::UNSPECIFIED);
    assert!(pcp_reply_succeeded(&ok, &nonce, 8080));
    let mut failed = ok.clone();
    failed[3] = 4;
    assert!(!pcp_reply_succeeded(&failed, &nonce, 8080));
    assert!(!pcp_reply_succeeded(&ok, &[8u8; 12], 8080));
    assert!(!pcp_reply_succeeded(&ok, &nonce, 9090));
    assert!(!pcp_reply_succeeded(&ok[..59], &nonce, 8080));
}

#[test]
fn blocking_cleanup_fails_fast_when_gateway_unreachable() {
    // 127.0.0.1 上无监听端口：SOAP 连接立即被拒，不阻塞退出。
    let target = IgdTarget {
        service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".to_owned(),
        control_url: "http://127.0.0.1:1/ctl/IPConn".to_owned(),
        addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1)),
    };
    let cleanup = MappingCleanup::Upnp {
        target,
        local_port: 45678,
    };
    assert!(!release_cleanup_blocking(&cleanup));
}

#[test]
fn registry_register_and_unregister() {
    let target = IgdTarget {
        service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".to_owned(),
        control_url: "http://127.0.0.1:1/ctl/IPConn".to_owned(),
        addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1)),
    };
    let id = register_cleanup(MappingCleanup::Upnp {
        target,
        local_port: 40001,
    });
    assert!(registry().iter().any(|item| item.id == id));
    unregister_cleanup(id);
    assert!(registry().iter().all(|item| item.id != id));
}

#[test]
fn build_http_request_and_parse_response_roundtrip() {
    let request = build_http_request(
        "192.168.1.1:5000".parse().unwrap(),
        "POST",
        "/ctl/IPConn",
        &[("SOAPAction", "\"urn:test#DeletePortMapping\"")],
        "<xml/>",
    );
    assert!(request.starts_with("POST /ctl/IPConn HTTP/1.1\r\n"));
    assert!(request.contains("Host: 192.168.1.1:5000\r\n"));
    assert!(request.contains("SOAPAction: \"urn:test#DeletePortMapping\"\r\n"));
    assert!(request.contains("Content-Length: 6\r\n"));

    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    assert_eq!(parse_http_response(raw), Some((200, "ok".to_owned())));
    assert!(parse_http_response(b"garbage").is_none());
}
