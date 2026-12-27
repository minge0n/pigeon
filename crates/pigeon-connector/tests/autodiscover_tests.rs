use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pigeon_connector::autodiscover::{
    DEFAULT_AUTODISCOVER_TIMEOUT, DetectedProvider, DnsError, DnsResolver, MxRecord, SrvRecord,
    SystemDnsResolver, autodiscover_domain_with_resolver, encode_dns_query,
    is_safe_discovered_hostname, parse_mx_response, parse_resolv_conf, parse_srv_response,
    parse_txt_response,
};
use tokio::net::UdpSocket;

#[derive(Default)]
struct FakeDnsResolver {
    mx: HashMap<String, Vec<MxRecord>>,
    txt: HashMap<String, Vec<String>>,
    srv: HashMap<String, Vec<SrvRecord>>,
    delay: Option<Duration>,
}

impl FakeDnsResolver {
    fn with_mx(mut self, domain: &str, records: Vec<(u16, &str)>) -> Self {
        self.mx.insert(
            domain.to_ascii_lowercase(),
            records
                .into_iter()
                .map(|(preference, exchange)| MxRecord {
                    preference,
                    exchange: exchange.to_string(),
                })
                .collect(),
        );
        self
    }

    fn with_txt(mut self, domain: &str, records: Vec<&str>) -> Self {
        self.txt.insert(
            domain.to_ascii_lowercase(),
            records.into_iter().map(str::to_string).collect(),
        );
        self
    }

    fn with_srv(mut self, name: &str, records: Vec<(u16, u16, u16, &str)>) -> Self {
        self.srv.insert(
            name.to_ascii_lowercase(),
            records
                .into_iter()
                .map(|(priority, weight, port, target)| SrvRecord {
                    priority,
                    weight,
                    port,
                    target: target.to_string(),
                })
                .collect(),
        );
        self
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }
}

#[async_trait]
impl DnsResolver for FakeDnsResolver {
    async fn lookup_mx(&self, domain: &str) -> Result<Vec<MxRecord>, DnsError> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        Ok(self
            .mx
            .get(&domain.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default())
    }

    async fn lookup_txt(&self, domain: &str) -> Result<Vec<String>, DnsError> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        Ok(self
            .txt
            .get(&domain.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default())
    }

    async fn lookup_srv(&self, name: &str) -> Result<Vec<SrvRecord>, DnsError> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        Ok(self
            .srv
            .get(&name.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default())
    }
}

#[tokio::test]
async fn mx_records_map_every_hosted_provider_and_respect_lowest_preference() {
    let cases = [
        ("aspmx.l.google.com.", DetectedProvider::GoogleWorkspace),
        (
            "alt1.aspmx.l.googlemail.com",
            DetectedProvider::GoogleWorkspace,
        ),
        ("mx01.mail.icloud.com", DetectedProvider::ICloudCustomDomain),
        ("in1-smtp.messagingengine.com", DetectedProvider::Fastmail),
        ("mx.zoho.eu", DetectedProvider::Zoho),
        ("aspmx1.migadu.com", DetectedProvider::Migadu),
        ("mailserver.purelymail.com", DetectedProvider::Purelymail),
        (
            "acme-com.mail.protection.outlook.com",
            DetectedProvider::Microsoft365,
        ),
        ("kr1-aspmx1.worksmobile.com", DetectedProvider::NaverWorks),
        ("mx1.naver.com", DetectedProvider::Naver),
        ("mx1.daum.net", DetectedProvider::Kakao),
        ("mail.protonmail.ch", DetectedProvider::ProtonMail),
    ];

    for (mx_host, expected_provider) in cases {
        let resolver = FakeDnsResolver::default().with_mx(
            "acme.example",
            vec![(20, "backup.unknown.example"), (5, mx_host)],
        );
        let detected = autodiscover_domain_with_resolver(
            "acme.example",
            &resolver,
            DEFAULT_AUTODISCOVER_TIMEOUT,
        )
        .await
        .expect("autodiscover succeeds");
        assert_eq!(detected.as_ref(), Some(&expected_provider), "MX {mx_host}");
    }

    let ordered_resolver = FakeDnsResolver::default().with_mx(
        "priority.example",
        vec![
            (20, "aspmx.l.google.com"),
            (10, "in1-smtp.messagingengine.com"),
        ],
    );
    let detected = autodiscover_domain_with_resolver(
        "priority.example",
        &ordered_resolver,
        DEFAULT_AUTODISCOVER_TIMEOUT,
    )
    .await
    .expect("priority lookup");
    assert_eq!(detected, Some(DetectedProvider::Fastmail));
}

#[tokio::test]
async fn spf_txt_fallback_detects_provider_when_mx_is_generic() {
    let resolver = FakeDnsResolver::default()
        .with_mx("relay.example", vec![(10, "mx.relay-gateway.example")])
        .with_txt(
            "relay.example",
            vec![
                "google-site-verification=abc",
                "v=spf1 include:_spf.google.com ~all",
            ],
        );

    let detected =
        autodiscover_domain_with_resolver("relay.example", &resolver, DEFAULT_AUTODISCOVER_TIMEOUT)
            .await
            .expect("SPF fallback");
    assert_eq!(detected, Some(DetectedProvider::GoogleWorkspace));
}

#[tokio::test]
async fn generic_srv_discovery_prefers_submissions_and_discovers_caldavs() {
    let resolver = FakeDnsResolver::default()
        .with_srv(
            "_imaps._tcp.custom.example",
            vec![
                (20, 10, 993, "backup-imap.custom.example"),
                (10, 5, 993, "imap-low.custom.example"),
                (10, 50, 993, "imap.custom.example."),
            ],
        )
        .with_srv(
            "_submissions._tcp.custom.example",
            vec![(0, 1, 465, "smtp.custom.example.")],
        )
        .with_srv(
            "_submission._tcp.custom.example",
            vec![(0, 1, 587, "msa.custom.example.")],
        )
        .with_srv(
            "_caldavs._tcp.custom.example",
            vec![(0, 1, 8443, "cal.custom.example.")],
        );

    let detected = autodiscover_domain_with_resolver(
        "custom.example",
        &resolver,
        DEFAULT_AUTODISCOVER_TIMEOUT,
    )
    .await
    .expect("SRV lookup");
    assert_eq!(
        detected,
        Some(DetectedProvider::DiscoveredServers {
            imap_host: "imap.custom.example".to_string(),
            imap_port: 993,
            smtp_host: "smtp.custom.example".to_string(),
            smtp_port: 465,
            caldav_url: Some("https://cal.custom.example:8443".to_string()),
        })
    );

    let submission_only = FakeDnsResolver::default()
        .with_srv(
            "_imaps._tcp.sub.example",
            vec![(0, 1, 993, "imap.sub.example")],
        )
        .with_srv(
            "_submission._tcp.sub.example",
            vec![(0, 1, 587, "smtp.sub.example")],
        )
        .with_srv(
            "_caldavs._tcp.sub.example",
            vec![(0, 1, 443, "caldav.sub.example")],
        );
    let detected = autodiscover_domain_with_resolver(
        "sub.example",
        &submission_only,
        DEFAULT_AUTODISCOVER_TIMEOUT,
    )
    .await
    .expect("submission fallback");
    assert_eq!(
        detected,
        Some(DetectedProvider::DiscoveredServers {
            imap_host: "imap.sub.example".to_string(),
            imap_port: 993,
            smtp_host: "smtp.sub.example".to_string(),
            smtp_port: 587,
            caldav_url: Some("https://caldav.sub.example".to_string()),
        })
    );
}

#[tokio::test]
async fn untrusted_dns_srv_targets_are_rejected() {
    for bad in [
        "",
        ".",
        "localhost",
        "imap.localhost",
        "mail.local",
        "mail.internal",
        "mail.home.arpa",
        "127.0.0.1",
        "10.0.0.5",
        "::1",
        "[::1]",
        "-bad.example.com",
        "bad-.example.com",
        "bad..example.com",
        "singlelabel",
    ] {
        assert!(!is_safe_discovered_hostname(bad), "should reject {bad:?}");
    }
    assert!(is_safe_discovered_hostname("imap.example.com."));

    let hostile = FakeDnsResolver::default()
        .with_srv("_imaps._tcp.evil.example", vec![(0, 1, 993, "127.0.0.1")])
        .with_srv(
            "_submissions._tcp.evil.example",
            vec![(0, 1, 465, "localhost")],
        );
    let detected =
        autodiscover_domain_with_resolver("evil.example", &hostile, DEFAULT_AUTODISCOVER_TIMEOUT)
            .await
            .expect("hostile SRV returns None");
    assert_eq!(detected, None);
}

#[tokio::test]
async fn autodiscover_enforces_timeout_and_rejects_invalid_domains() {
    let slow = FakeDnsResolver::default().with_delay(Duration::from_millis(200));
    let err = autodiscover_domain_with_resolver("slow.example", &slow, Duration::from_millis(25))
        .await
        .expect_err("must time out");
    assert_eq!(err, DnsError::TimedOut);

    let fast = FakeDnsResolver::default();
    let invalid = autodiscover_domain_with_resolver("localhost", &fast, Duration::from_secs(1))
        .await
        .expect_err("localhost domain rejected");
    assert!(matches!(invalid, DnsError::InvalidDomain(_)));
}

#[test]
fn resolv_conf_and_rfc1035_wire_parsers_decode_mx_txt_and_srv() {
    let servers = parse_resolv_conf(
        "# generated\nsearch corp.local\nnameserver 1.1.1.1\nnameserver 2606:4700:4700::1111 # comment\nnameserver 1.1.1.1\n",
    );
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0].to_string(), "1.1.1.1:53");
    assert_eq!(servers[1].to_string(), "[2606:4700:4700::1111]:53");

    let mut mx_resp = encode_dns_query(0x1234, "acme.example", 15).expect("query");
    mx_resp[2] = 0x81;
    mx_resp[3] = 0x80;
    mx_resp[7] = 1;
    // Name pointer to question at offset 12 (0xC00C), type MX (15), class IN (1), TTL 60
    mx_resp.extend_from_slice(&[0xC0, 0x0C, 0, 15, 0, 1, 0, 0, 0, 60]);
    // RDATA: pref 10 + "aspmx.l.google.com"
    let rdata = [
        0, 10, 5, b'a', b's', b'p', b'm', b'x', 1, b'l', 6, b'g', b'o', b'o', b'g', b'l', b'e', 3,
        b'c', b'o', b'm', 0,
    ];
    mx_resp.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    mx_resp.extend_from_slice(&rdata);
    let parsed_mx = parse_mx_response(&mx_resp).expect("parse MX");
    assert_eq!(
        parsed_mx,
        vec![MxRecord {
            preference: 10,
            exchange: "aspmx.l.google.com".to_string(),
        }]
    );

    let mut txt_resp = encode_dns_query(0x1235, "acme.example", 16).expect("query");
    txt_resp[2] = 0x81;
    txt_resp[3] = 0x80;
    txt_resp[7] = 1;
    txt_resp.extend_from_slice(&[0xC0, 0x0C, 0, 16, 0, 1, 0, 0, 0, 60]);
    let s1 = b"v=spf1 ";
    let s2 = b"include:_spf.google.com ~all";
    let rlen = (1 + s1.len() + 1 + s2.len()) as u16;
    txt_resp.extend_from_slice(&rlen.to_be_bytes());
    txt_resp.push(s1.len() as u8);
    txt_resp.extend_from_slice(s1);
    txt_resp.push(s2.len() as u8);
    txt_resp.extend_from_slice(s2);
    let parsed_txt = parse_txt_response(&txt_resp).expect("parse TXT");
    assert_eq!(parsed_txt, vec!["v=spf1 include:_spf.google.com ~all"]);

    let mut srv_resp = encode_dns_query(0x1236, "_imaps._tcp.acme.example", 33).expect("query");
    srv_resp[2] = 0x81;
    srv_resp[3] = 0x80;
    srv_resp[7] = 1;
    srv_resp.extend_from_slice(&[0xC0, 0x0C, 0, 33, 0, 1, 0, 0, 0, 60]);
    let target = [
        4, b'i', b'm', b'a', b'p', 4, b'a', b'c', b'm', b'e', 7, b'e', b'x', b'a', b'm', b'p',
        b'l', b'e', 0,
    ];
    let rlen = (6 + target.len()) as u16;
    srv_resp.extend_from_slice(&rlen.to_be_bytes());
    srv_resp.extend_from_slice(&0u16.to_be_bytes());
    srv_resp.extend_from_slice(&5u16.to_be_bytes());
    srv_resp.extend_from_slice(&993u16.to_be_bytes());
    srv_resp.extend_from_slice(&target);
    let parsed_srv = parse_srv_response(&srv_resp).expect("parse SRV");
    assert_eq!(
        parsed_srv,
        vec![SrvRecord {
            priority: 0,
            weight: 5,
            port: 993,
            target: "imap.acme.example".to_string(),
        }]
    );
}

#[tokio::test]
async fn system_dns_resolver_roundtrips_mx_over_loopback_udp() {
    let server = UdpSocket::bind("127.0.0.1:0").await.expect("bind udp");
    let addr = server.local_addr().expect("local addr");

    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        if let Ok((len, peer)) = server.recv_from(&mut buf).await {
            let mut resp = buf[..len].to_vec();
            resp[2] = 0x81;
            resp[3] = 0x80;
            resp[7] = 1;
            resp.extend_from_slice(&[0xC0, 0x0C, 0, 15, 0, 1, 0, 0, 0, 60]);
            let rdata = [
                0, 1, 4, b's', b'm', b't', b'p', 6, b'g', b'o', b'o', b'g', b'l', b'e', 3, b'c',
                b'o', b'm', 0,
            ];
            resp.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
            resp.extend_from_slice(&rdata);
            let _ = server.send_to(&resp, peer).await;
        }
    });

    let resolver = SystemDnsResolver::with_nameservers(vec![addr]);
    let detected =
        autodiscover_domain_with_resolver("loopback.example", &resolver, Duration::from_secs(2))
            .await
            .expect("loopback udp mx");
    assert_eq!(detected, Some(DetectedProvider::GoogleWorkspace));
}

#[tokio::test]
async fn system_dns_resolver_fails_over_from_blackhole_nameserver_with_random_tx_ids() {
    let blackhole = UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind blackhole");
    let blackhole_addr = blackhole.local_addr().expect("blackhole addr");
    let healthy = UdpSocket::bind("127.0.0.1:0").await.expect("bind healthy");
    let healthy_addr = healthy.local_addr().expect("healthy addr");

    let seen_tx_ids = Arc::new(std::sync::Mutex::new(Vec::<u16>::new()));
    let seen_tx_ids_srv = Arc::clone(&seen_tx_ids);

    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((len, peer)) = healthy.recv_from(&mut buf).await {
            if len >= 2 {
                let tx_id = u16::from_be_bytes([buf[0], buf[1]]);
                seen_tx_ids_srv.lock().expect("tx lock").push(tx_id);
            }
            let mut resp = buf[..len].to_vec();
            resp[2] = 0x81;
            resp[3] = 0x80;
            resp[7] = 1;
            resp.extend_from_slice(&[0xC0, 0x0C, 0, 15, 0, 1, 0, 0, 0, 60]);
            let rdata = [
                0, 1, 4, b's', b'm', b't', b'p', 6, b'g', b'o', b'o', b'g', b'l', b'e', 3, b'c',
                b'o', b'm', 0,
            ];
            resp.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
            resp.extend_from_slice(&rdata);
            let _ = healthy.send_to(&resp, peer).await;
        }
    });

    let resolver = SystemDnsResolver::with_nameservers(vec![blackhole_addr, healthy_addr])
        .with_per_server_timeout(Duration::from_millis(120));
    let detected = autodiscover_domain_with_resolver(
        "failover.example",
        &resolver,
        Duration::from_millis(900),
    )
    .await
    .expect("must fail over from blackhole to healthy nameserver within budget");
    assert_eq!(detected, Some(DetectedProvider::GoogleWorkspace));

    let direct_resolver = SystemDnsResolver::with_nameservers(vec![healthy_addr]);
    for _ in 0..4 {
        let _ = direct_resolver.lookup_mx("failover.example").await;
    }
    let tx_ids = seen_tx_ids.lock().expect("tx lock").clone();
    assert!(tx_ids.len() >= 5);
    let strictly_sequential = tx_ids
        .windows(2)
        .all(|pair| pair[1] == pair[0].wrapping_add(1));
    assert!(
        !strictly_sequential,
        "DNS transaction IDs must not be sequential: {tx_ids:?}"
    );
    drop(blackhole);
}
