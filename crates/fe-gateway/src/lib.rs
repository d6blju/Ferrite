//! IM approval & dispatch gateway supporting Telegram, Feishu, and WeCom.
//! Natural language rendering happens only at this boundary (never in the internal loop).

use fe_proto::RiskLevel;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("IM API error ({status}): {body}")]
    Api { status: u16, body: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GatewayPlatform {
    Telegram,
    Feishu,
    WeCom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardKind {
    R3Approval {
        task_id: String,
        step_seq: u32,
        target: String,
        command: String,
        risk: RiskLevel,
    },
    NewDevicePrompt {
        task_id: String,
        addr: String,
        os: String,
        methods: Vec<String>,
        suggested_alias: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalCard {
    pub title: String,
    pub body: String,
    pub kind: CardKind,
}

impl ApprovalCard {
    pub fn for_r3(
        task_id: impl Into<String>,
        step_seq: u32,
        target: impl Into<String>,
        command: impl Into<String>,
    ) -> Self {
        let tid = task_id.into();
        let tgt = target.into();
        let cmd = command.into();
        Self {
            title: format!("Ferrite 高危操作审批 ({tid} #{step_seq})"),
            body: format!("目标: {tgt}\n命令: {cmd}\n风险等级: R3\n回复 `/approve {tid} {step_seq}` 放行，或 `/reject {tid} {step_seq}` 拒绝。"),
            kind: CardKind::R3Approval {
                task_id: tid,
                step_seq,
                target: tgt,
                command: cmd,
                risk: RiskLevel::R3,
            },
        }
    }

    pub fn for_new_device(
        task_id: impl Into<String>,
        addr: impl Into<String>,
        os: impl Into<String>,
        methods: Vec<String>,
        suggested_alias: impl Into<String>,
    ) -> Self {
        let tid = task_id.into();
        let a = addr.into();
        let o = os.into();
        let alias = suggested_alias.into();
        let m_str = methods.join(", ");
        Self {
            title: format!("发现新设备 {a}"),
            body: format!("系统: {o}\n可用连接方式: [{m_str}]\n建议别名: {alias}\n回复 `/dev {alias} {a} global` 登记并继续任务 {tid}。"),
            kind: CardKind::NewDevicePrompt {
                task_id: tid,
                addr: a,
                os: o,
                methods,
                suggested_alias: alias,
            },
        }
    }

    pub fn render_payload(&self, platform: GatewayPlatform) -> Value {
        match platform {
            GatewayPlatform::Telegram => {
                let buttons = match &self.kind {
                    CardKind::R3Approval {
                        task_id, step_seq, ..
                    } => json!([[
                        {"text": "批准执行", "callback_data": format!("/approve {task_id} {step_seq}")},
                        {"text": "拒绝", "callback_data": format!("/reject {task_id} {step_seq}")}
                    ]]),
                    CardKind::NewDevicePrompt {
                        addr,
                        suggested_alias,
                        ..
                    } => json!([[
                        {"text": format!("登记全局 @{suggested_alias}"), "callback_data": format!("/dev {suggested_alias} {addr} global")},
                        {"text": "仅本次", "callback_data": format!("/dev {suggested_alias} {addr} session")}
                    ]]),
                };
                json!({
                    "text": format!("{}\n\n{}", self.title, self.body),
                    "reply_markup": { "inline_keyboard": buttons }
                })
            }
            GatewayPlatform::Feishu => {
                json!({
                    "msg_type": "interactive",
                    "card": {
                        "header": { "title": { "tag": "plain_text", "content": self.title } },
                        "elements": [
                            { "tag": "markdown", "content": self.body }
                        ]
                    }
                })
            }
            GatewayPlatform::WeCom => {
                json!({
                    "msgtype": "markdown",
                    "markdown": {
                        "content": format!("### {}\n{}", self.title, self.body)
                    }
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayCommand {
    SubmitTask {
        goal: String,
        sender: String,
    },
    Approve {
        task_id: String,
        step_seq: u32,
        approved: bool,
        approver: String,
    },
    RegisterDevice {
        alias: String,
        addr: String,
        scope: String,
    },
}

/// Parse incoming IM text/callback commands into structured runtime directives.
pub fn parse_incoming_command(text: &str, sender: &str) -> Option<GatewayCommand> {
    let trimmed = text.trim();
    if let Some(goal) = trimmed.strip_prefix("/run ") {
        let g = goal.trim();
        if !g.is_empty() {
            return Some(GatewayCommand::SubmitTask {
                goal: g.to_string(),
                sender: sender.to_string(),
            });
        }
    }
    if let Some(rest) = trimmed.strip_prefix("/approve ") {
        let mut parts = rest.split_whitespace();
        let tid = parts.next()?;
        let seq: u32 = parts.next()?.parse().ok()?;
        return Some(GatewayCommand::Approve {
            task_id: tid.to_string(),
            step_seq: seq,
            approved: true,
            approver: sender.to_string(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("/reject ") {
        let mut parts = rest.split_whitespace();
        let tid = parts.next()?;
        let seq: u32 = parts.next()?.parse().ok()?;
        return Some(GatewayCommand::Approve {
            task_id: tid.to_string(),
            step_seq: seq,
            approved: false,
            approver: sender.to_string(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("/dev ") {
        let mut parts = rest.split_whitespace();
        let alias = parts.next()?;
        let addr = parts.next()?;
        let scope = parts.next().unwrap_or("global");
        return Some(GatewayCommand::RegisterDevice {
            alias: alias.to_string(),
            addr: addr.to_string(),
            scope: scope.to_string(),
        });
    }
    None
}

/// Telegram Bot API client supporting sendMessage + getUpdates long polling.
pub struct TelegramClient {
    http: Client,
    base_url: String,
    token: String,
}

impl TelegramClient {
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            http: Client::new(),
            base_url: "https://api.telegram.org".to_string(),
            token: token.into(),
        }
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into().trim_end_matches('/').to_string();
        self
    }

    pub async fn send_card(&self, chat_id: &str, card: &ApprovalCard) -> Result<(), GatewayError> {
        let mut payload = card.render_payload(GatewayPlatform::Telegram);
        payload["chat_id"] = json!(chat_id);
        let url = format!("{}/bot{}/sendMessage", self.base_url, self.token);
        let resp = self.http.post(url).json(&payload).send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(GatewayError::Api {
                status: status.as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(())
    }
}

/// Feishu webhook / app card sender.
pub struct FeishuClient {
    http: Client,
    webhook_url: String,
}

impl FeishuClient {
    pub fn new(webhook_url: impl Into<String>) -> Self {
        Self {
            http: Client::new(),
            webhook_url: webhook_url.into(),
        }
    }

    pub async fn send_card(&self, card: &ApprovalCard) -> Result<(), GatewayError> {
        let payload = card.render_payload(GatewayPlatform::Feishu);
        let resp = self.http.post(&self.webhook_url).json(&payload).send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(GatewayError::Api {
                status: status.as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn card_rendering_and_command_parsing() {
        let r3 = ApprovalCard::for_r3("t-1", 4, "@prod", "rm -rf /tmp/old");
        let tg = r3.render_payload(GatewayPlatform::Telegram);
        assert!(tg["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap()
            .contains("/approve t-1 4"));
        let fs = r3.render_payload(GatewayPlatform::Feishu);
        assert_eq!(fs["msg_type"], "interactive");
        let wc = r3.render_payload(GatewayPlatform::WeCom);
        assert_eq!(wc["msgtype"], "markdown");

        assert_eq!(
            parse_incoming_command("/approve t-1 4", "telegram:u1"),
            Some(GatewayCommand::Approve {
                task_id: "t-1".into(),
                step_seq: 4,
                approved: true,
                approver: "telegram:u1".into(),
            })
        );
        assert_eq!(
            parse_incoming_command("/run check nginx", "feishu:u2"),
            Some(GatewayCommand::SubmitTask {
                goal: "check nginx".into(),
                sender: "feishu:u2".into(),
            })
        );
        assert_eq!(
            parse_incoming_command("/dev 215 192.168.1.215 global", "tg:u1"),
            Some(GatewayCommand::RegisterDevice {
                alias: "215".into(),
                addr: "192.168.1.215".into(),
                scope: "global".into(),
            })
        );
    }

    #[tokio::test]
    async fn telegram_and_feishu_send_card_via_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                        .await;
                }
            }
        });

        let card = ApprovalCard::for_new_device(
            "t-2",
            "192.168.1.215",
            "windows",
            vec!["ssh".into(), "winrm".into()],
            "215",
        );

        let tg = TelegramClient::new("tok123").with_base_url(format!("http://{addr}"));
        tg.send_card("chat99", &card).await.unwrap();

        let feishu = FeishuClient::new(format!("http://{addr}/hook"));
        feishu.send_card(&card).await.unwrap();
    }
}
