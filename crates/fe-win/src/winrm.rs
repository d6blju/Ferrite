use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use reqwest::Client;

use crate::WinError;

pub const DEFAULT_WINRM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_WINRM_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

fn wsman_stdout_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)<rsp:Stdout[^>]*>(.*?)</rsp:Stdout>").expect("valid wsman stdout regex")
    })
}

fn wsman_rc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"<rsp:ExitCode[^>]*>(-?\d+)</rsp:ExitCode>").expect("valid wsman rc regex")
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinRmResult {
    pub rc: Option<i32>,
    pub output: String,
}

/// Lightweight WS-Man SOAP WinRM client with 5s connect and 10s idle timeouts.
#[derive(Debug, Clone)]
pub struct WinRmClient {
    connect_timeout: Duration,
    idle_timeout: Duration,
}

impl Default for WinRmClient {
    fn default() -> Self {
        Self::new()
    }
}

impl WinRmClient {
    pub fn new() -> Self {
        Self {
            connect_timeout: DEFAULT_WINRM_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_WINRM_IDLE_TIMEOUT,
        }
    }

    pub fn with_timeouts(mut self, connect_timeout: Duration, idle_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.idle_timeout = idle_timeout;
        self
    }

    pub fn build_soap_envelope(&self, command: &str) -> String {
        let escaped = command
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:wsa="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:wsman="http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd" xmlns:rsp="http://schemas.microsoft.com/wbem/wsman/1/windows/shell">
  <s:Header>
    <wsa:Action>http://schemas.microsoft.com/wbem/wsman/1/windows/shell/Command</wsa:Action>
  </s:Header>
  <s:Body>
    <rsp:CommandLine>
      <rsp:Command>{escaped}</rsp:Command>
    </rsp:CommandLine>
  </s:Body>
</s:Envelope>"#
        )
    }

    /// Execute a command against a WinRM endpoint (e.g. `http://192.168.1.215:5985/wsman`).
    pub async fn execute(
        &self,
        endpoint: &str,
        user: &str,
        password: Option<&str>,
        command: &str,
    ) -> Result<WinRmResult, WinError> {
        let client = Client::builder()
            .connect_timeout(self.connect_timeout)
            .timeout(self.idle_timeout)
            .build()?;

        let soap = self.build_soap_envelope(command);
        let mut req = client
            .post(endpoint)
            .header("Content-Type", "application/soap+xml;charset=UTF-8")
            .body(soap);

        if !user.is_empty() {
            req = req.basic_auth(user, password);
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                if e.is_connect() {
                    return Err(WinError::ConnectTimeout {
                        endpoint: endpoint.to_string(),
                        reason: e.to_string(),
                    });
                }
                if e.is_timeout() {
                    return Err(WinError::IdleTimeout {
                        endpoint: endpoint.to_string(),
                    });
                }
                return Err(WinError::Transport(e));
            }
        };

        let status = resp.status();
        let body = match resp.text().await {
            Ok(b) => b,
            Err(e) if e.is_timeout() => {
                return Err(WinError::IdleTimeout {
                    endpoint: endpoint.to_string(),
                });
            }
            Err(e) => return Err(WinError::Transport(e)),
        };

        if !status.is_success() {
            return Err(WinError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }

        let output = if let Some(cap) = wsman_stdout_re().captures(&body) {
            cap[1].trim().to_string()
        } else {
            body.clone()
        };
        let rc = wsman_rc_re()
            .captures(&body)
            .and_then(|c| c[1].parse::<i32>().ok())
            .or(Some(0));

        Ok(WinRmResult { rc, output })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn winrm_soap_execute_and_idle_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Spawn mock WinRM server: first request succeeds, second hangs to trigger E:IDLE_TIMEOUT.
        tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = s1.read(&mut buf).await;
            let xml = r#"<s:Envelope><s:Body><rsp:ReceiveResponse><rsp:Stdout>Running</rsp:Stdout><rsp:ExitCode>0</rsp:ExitCode></rsp:ReceiveResponse></s:Body></s:Envelope>"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                xml.len(),
                xml
            );
            let _ = s1.write_all(resp.as_bytes()).await;

            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = s2.read(&mut buf).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client = WinRmClient::new()
            .with_timeouts(Duration::from_millis(400), Duration::from_millis(400));
        let endpoint = format!("http://{addr}/wsman");

        let ok = client
            .execute(&endpoint, "admin", Some("pw"), "Get-Service backend")
            .await
            .unwrap();
        assert_eq!(ok.rc, Some(0));
        assert_eq!(ok.output, "Running");

        let err = client
            .execute(&endpoint, "admin", Some("pw"), "Start-Sleep 30")
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("E:IDLE_TIMEOUT"));
    }
}
