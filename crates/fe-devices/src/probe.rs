use std::time::Duration;

use tokio::net::TcpStream;

use crate::registry::{ConnMethod, DeviceOs, DeviceRegistry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub addr: String,
    pub open_ports: Vec<u16>,
    pub inferred_os: DeviceOs,
    pub recommended_methods: Vec<ConnMethod>,
    pub suggested_alias: String,
}

/// Probe standard remote ports (`22`, `5985`, `5986`, `3389`) to detect OS and
/// available connection protocols for an unregistered device.
pub async fn probe_device(
    addr: &str,
    registry: &DeviceRegistry,
    timeout: Duration,
) -> ProbeReport {
    let ports = [22u16, 5985, 5986, 3389];
    let futs = ports.iter().map(|&p| async move {
        let target = format!("{addr}:{p}");
        let ok = tokio::time::timeout(timeout, TcpStream::connect(&target))
            .await
            .is_ok_and(|res| res.is_ok());
        (p, ok)
    });

    let results = futures_join_4(futs).await;
    let open_ports: Vec<u16> = results
        .into_iter()
        .filter_map(|(p, ok)| if ok { Some(p) } else { None })
        .collect();

    let has_ssh = open_ports.contains(&22);
    let has_winrm = open_ports.contains(&5985) || open_ports.contains(&5986);
    let has_rdp = open_ports.contains(&3389);

    let inferred_os = if has_winrm || has_rdp {
        DeviceOs::Windows
    } else if has_ssh {
        DeviceOs::Linux
    } else {
        DeviceOs::Unknown
    };

    let mut recommended_methods = Vec::new();
    if has_ssh {
        recommended_methods.push(ConnMethod::Ssh);
    }
    if has_winrm {
        recommended_methods.push(ConnMethod::WinRm);
    }
    if has_rdp {
        recommended_methods.push(ConnMethod::Rdp);
    }
    if recommended_methods.is_empty() {
        recommended_methods.push(ConnMethod::Ssh);
    }

    let suggested_alias = registry.suggest_alias(addr, inferred_os);

    ProbeReport {
        addr: addr.to_string(),
        open_ports,
        inferred_os,
        recommended_methods,
        suggested_alias,
    }
}

async fn futures_join_4<F>(mut iter: impl Iterator<Item = F>) -> Vec<(u16, bool)>
where
    F: std::future::Future<Output = (u16, bool)>,
{
    let f1 = iter.next().unwrap();
    let f2 = iter.next().unwrap();
    let f3 = iter.next().unwrap();
    let f4 = iter.next().unwrap();
    let (r1, r2, r3, r4) = tokio::join!(f1, f2, f3, f4);
    vec![r1, r2, r3, r4]
}

/// Render the interactive registration prompt card for `ferctl` / IM approval.
pub fn format_probe_card(report: &ProbeReport) -> String {
    let ports_str = if report.open_ports.is_empty() {
        "none".to_string()
    } else {
        report
            .open_ports
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    let methods = report
        .recommended_methods
        .iter()
        .map(|m| format!("[{}]", m.as_str()))
        .collect::<Vec<_>>()
        .join(" ");

    format!(
        "E:UNREGISTERED_DEVICE {} (os={}, ports=[{}])\nMethods: {}\nScope: [global] [project] [session]\nAlias: [{}]",
        report.addr,
        report.inferred_os.as_str(),
        ports_str,
        methods,
        report.suggested_alias
    )
}
