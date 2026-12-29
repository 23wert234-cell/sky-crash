//! Playwright-speed Chrome DevTools Protocol (CDP) client for Chromium/Helium/Brave/Chrome.
//!
//! Zero extra crate dependencies: uses `reqwest` for `/json/list` + `/json/new` discovery and
//! a minimal RFC 6455 WebSocket client over `tokio::net::TcpStream` for instant `Runtime.evaluate`
//! DOM snapshotting, clicking, typing, and scrolling — zero screenshots, zero OCR, zero cursor moves.

use crate::types::UIElement;
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::Url;

#[derive(Debug, Clone, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "type", default)]
    pub target_type: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub ws_url: String,
}

#[derive(Debug, Clone)]
pub struct BrowserCdpClient {
    base_url: String,
    http: reqwest::Client,
}

impl BrowserCdpClient {
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        let raw = base_url.into();
        let trimmed = raw.trim().trim_end_matches('/').to_string();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(180))
            .timeout(Duration::from_millis(1200))
            .tcp_nodelay(true)
            .build()
            .context("Failed to build CDP HTTP client")?;
        Ok(Self {
            base_url: trimmed,
            http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Fast ~180 ms probe to check whether a Chromium-based browser exposes `--remote-debugging-port`.
    pub async fn is_available(&self) -> bool {
        if self.base_url.is_empty() {
            return false;
        }
        let url = format!("{}/json/version", self.base_url);
        matches!(self.http.get(&url).send().await, Ok(r) if r.status().is_success())
    }

    /// List open page targets (tabs) in order.
    pub async fn list_tabs(&self) -> Result<Vec<CdpTarget>> {
        let url = format!("{}/json/list", self.base_url);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("CDP /json/list failed ({url})"))?;
        if !resp.status().is_success() {
            bail!("CDP /json/list returned {}", resp.status());
        }
        let targets: Vec<CdpTarget> = resp.json().await.context("Invalid CDP target JSON")?;
        Ok(targets
            .into_iter()
            .filter(|t| t.target_type == "page" && !t.ws_url.is_empty())
            .collect())
    }

    /// Open a URL directly in a new tab via CDP HTTP (`/json/new?<url>`), ~5-15 ms.
    pub async fn open_url_fast(&self, target_url: &str) -> Result<CdpTarget> {
        let encoded = url::form_urlencoded::byte_serialize(target_url.as_bytes()).collect::<String>();
        let put_url = format!("{}/json/new?{encoded}", self.base_url);
        let resp = self
            .http
            .put(&put_url)
            .send()
            .await
            .with_context(|| format!("CDP /json/new failed ({put_url})"))?;
        if !resp.status().is_success() {
            bail!("CDP /json/new returned {}", resp.status());
        }
        let target: CdpTarget = resp.json().await.context("Invalid CDP /json/new JSON")?;
        let _ = self
            .http
            .get(format!("{}/json/activate/{}", self.base_url, target.id))
            .send()
            .await;
        Ok(target)
    }

    /// Extract visible interactive DOM elements from the active tab using `Runtime.evaluate`.
    /// Each element is stamped with `data-sc-id="<id>"` so subsequent click/type calls hit the
    /// exact DOM node in milliseconds without moving the mouse cursor or running OCR.
    pub async fn snapshot_elements(&self, max_elements: usize) -> Result<Vec<UIElement>> {
        let tab = self
            .list_tabs()
            .await?
            .into_iter()
            .next()
            .context("No active CDP page tab found")?;
        let js = build_dom_snapshot_js(max_elements.clamp(10, 200));
        let val = cdp_eval_js(&tab.ws_url, &js).await?;
        parse_dom_elements_value(&val)
    }

    /// Click an element stamped with `data-sc-id` directly inside the active tab's DOM.
    pub async fn click_element(&self, element_id: u32) -> Result<bool> {
        let tab = self
            .list_tabs()
            .await?
            .into_iter()
            .next()
            .context("No active CDP page tab found")?;
        let js = format!(
            "(()=>{{const el=document.querySelector('[data-sc-id=\"{element_id}\"]');if(!el)return false;el.scrollIntoView({{block:'center',inline:'center'}});el.focus();el.click();return true;}})()"
        );
        let val = cdp_eval_js(&tab.ws_url, &js).await?;
        Ok(val.as_bool().unwrap_or(false))
    }

    /// Focus and type text into an element stamped with `data-sc-id` directly inside the DOM.
    pub async fn type_text(
        &self,
        element_id: u32,
        text: &str,
        clear_first: bool,
        press_enter: bool,
    ) -> Result<bool> {
        let tab = self
            .list_tabs()
            .await?
            .into_iter()
            .next()
            .context("No active CDP page tab found")?;
        let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
        let js = format!(
            "(()=>{{const el=document.querySelector('[data-sc-id=\"{element_id}\"]');if(!el)return false;el.focus();const txt={text_json};const clear={clear_first};if('value' in el){{el.value=clear?txt:(el.value+txt);el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));}}else if(el.isContentEditable){{if(clear)el.textContent='';document.execCommand('insertText',false,txt);}}if({press_enter}){{const ev={{key:'Enter',code:'Enter',keyCode:13,which:13,bubbles:true}};el.dispatchEvent(new KeyboardEvent('keydown',ev));el.dispatchEvent(new KeyboardEvent('keyup',ev));if(el.form&&typeof el.form.requestSubmit==='function')el.form.requestSubmit();}}return true;}})()"
        );
        let val = cdp_eval_js(&tab.ws_url, &js).await?;
        Ok(val.as_bool().unwrap_or(false))
    }
}

/// Build the compact JS snippet that stamps visible interactive DOM nodes with `data-sc-id`.
pub fn build_dom_snapshot_js(max_elements: usize) -> String {
    format!(
        "(()=>{{const sel='a[href],button,input,textarea,select,[role=button],[role=link],[role=tab],[role=textbox],[contenteditable=true]';const out=[];let id=1;for(const el of document.querySelectorAll(sel)){{if(out.length>={max_elements})break;const r=el.getBoundingClientRect();if(r.width<4||r.height<4)continue;if(r.bottom<0||r.right<0||r.top>window.innerHeight||r.left>window.innerWidth)continue;const st=getComputedStyle(el);if(st.visibility==='hidden'||st.display==='none'||parseFloat(st.opacity)===0)continue;el.setAttribute('data-sc-id',String(id));const label=(el.innerText||el.getAttribute('aria-label')||el.getAttribute('placeholder')||el.getAttribute('title')||el.getAttribute('name')||'').trim().replace(/\\s+/g,' ').slice(0,80);const role=(el.getAttribute('role')||el.tagName||'').toLowerCase();const isPw=el.type==='password';out.push({{id,role:isPw?'password':role,label,x:Math.round(r.left),y:Math.round(r.top),w:Math.round(r.width),h:Math.round(r.height),cx:Math.round(r.left+r.width/2),cy:Math.round(r.top+r.height/2),flags:isPw?['password','cdp']:['cdp']}});id++;}}return out;}})()"
    )
}

/// Parse the JSON array returned by `build_dom_snapshot_js` into `UIElement` items.
pub fn parse_dom_elements_value(val: &Value) -> Result<Vec<UIElement>> {
    let arr = val
        .as_array()
        .context("CDP DOM snapshot did not return an array")?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let id = item.get("id").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        if id == 0 {
            continue;
        }
        let role = item
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("node")
            .to_string();
        let label = item
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let x = item.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let y = item.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let width = item.get("w").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
        let height = item.get("h").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
        let cx = item.get("cx").and_then(|v| v.as_i64()).unwrap_or(x as i64) as i32;
        let cy = item.get("cy").and_then(|v| v.as_i64()).unwrap_or(y as i64) as i32;
        let flags = item
            .get("flags")
            .and_then(|v| v.as_array())
            .map(|fs| {
                fs.iter()
                    .filter_map(|f| f.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_else(|| vec!["cdp".to_string()]);
        out.push(UIElement {
            id,
            role,
            label,
            value: None,
            x,
            y,
            width,
            height,
            cx,
            cy,
            flags,
        });
    }
    Ok(out)
}

/// Encode a single masked client-to-server RFC 6455 text WebSocket frame.
pub fn encode_ws_client_text_frame(payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x81); // FIN=1, opcode=text(1)
    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    frame
}

async fn read_ws_text_frame(stream: &mut TcpStream) -> Result<String> {
    loop {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await?;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7F) as u64;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await?;
            len = u16::from_be_bytes(ext) as u64;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await?;
            len = u64::from_be_bytes(ext);
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).await?;
        }
        let mut payload = vec![0u8; len as usize];
        stream.read_exact(&mut payload).await?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        match opcode {
            0x01 => return Ok(String::from_utf8_lossy(&payload).to_string()),
            0x08 => bail!("CDP WebSocket closed"),
            _ => continue,
        }
    }
}

async fn cdp_eval_js(ws_url: &str, expression: &str) -> Result<Value> {
    let parsed = Url::parse(ws_url).context("Invalid CDP ws_url")?;
    let host = parsed.host_str().context("CDP ws_url missing host")?;
    let port = parsed.port().unwrap_or(80);
    let path = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_string(),
    };

    let mut stream = tokio::time::timeout(
        Duration::from_millis(500),
        TcpStream::connect((host, port)),
    )
    .await
    .context("CDP WebSocket connect timed out")?
    .context("CDP WebSocket connect failed")?;
    let _ = stream.set_nodelay(true);

    let key = base64::engine::general_purpose::STANDARD.encode(uuid::Uuid::new_v4().as_bytes());
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;

    // Read HTTP 101 handshake response headers
    let mut resp_buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while !resp_buf.ends_with(b"\r\n\r\n") && resp_buf.len() < 4096 {
        stream.read_exact(&mut byte).await?;
        resp_buf.push(byte[0]);
    }
    let header_str = String::from_utf8_lossy(&resp_buf);
    if !header_str.contains("101") {
        bail!("CDP WebSocket upgrade failed: {header_str}");
    }

    let cmd = json!({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": {
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": false
        }
    });
    let frame = encode_ws_client_text_frame(cmd.to_string().as_bytes(), [0x12, 0x34, 0x56, 0x78]);
    stream.write_all(&frame).await?;

    let msg = tokio::time::timeout(Duration::from_millis(2000), async {
        loop {
            let txt = read_ws_text_frame(&mut stream).await?;
            let v: Value = serde_json::from_str(&txt)?;
            if v.get("id").and_then(|n| n.as_u64()) == Some(1) {
                return Ok::<Value, anyhow::Error>(v);
            }
        }
    })
    .await
    .context("CDP Runtime.evaluate timed out")??;

    if let Some(err) = msg.get("error") {
        bail!("CDP Runtime.evaluate error: {err}");
    }
    Ok(msg
        .pointer("/result/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_masked_ws_client_frame_correctly() {
        let payload = br#"{"id":1}"#;
        let mask = [0xAA, 0xBB, 0xCC, 0xDD];
        let frame = encode_ws_client_text_frame(payload, mask);
        assert_eq!(frame[0], 0x81);
        assert_eq!(frame[1], 0x80 | (payload.len() as u8));
        assert_eq!(&frame[2..6], &mask);
        for (i, &b) in payload.iter().enumerate() {
            assert_eq!(frame[6 + i] ^ mask[i % 4], b);
        }
    }

    #[test]
    fn parses_dom_snapshot_elements() {
        let raw = json!([
            {
                "id": 1,
                "role": "button",
                "label": "Compose",
                "x": 16,
                "y": 90,
                "w": 120,
                "h": 44,
                "cx": 76,
                "cy": 112,
                "flags": ["cdp"]
            }
        ]);
        let elems = parse_dom_elements_value(&raw).unwrap();
        assert_eq!(elems.len(), 1);
        assert_eq!(elems[0].id, 1);
        assert_eq!(elems[0].label, "Compose");
        assert_eq!(elems[0].cx, 76);
        assert_eq!(elems[0].flags, vec!["cdp".to_string()]);
    }
}
