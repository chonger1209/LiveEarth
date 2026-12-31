use crate::domain::{KYOTO_ORIGIN, ORIGIN, Observation, Stop, metadata};
use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};

#[derive(Debug)]
pub struct HttpFailure(pub u16);
impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "源站 HTTP {}", self.0)
    }
}
impl std::error::Error for HttpFailure {}
#[derive(Debug)]
pub struct RetryDelay(pub u64);
impl RetryDelay {
    pub const MAX_SECONDS: u64 = 24 * 60 * 60;

    pub fn duration(&self) -> Duration {
        Duration::from_secs(self.0.min(Self::MAX_SECONDS))
    }
}
impl std::fmt::Display for RetryDelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 > Self::MAX_SECONDS {
            return f.write_str("源站重试时间过大，按最多 24 小时处理");
        }
        write!(f, "源站要求 {} 秒后重试", self.0)
    }
}
impl std::error::Error for RetryDelay {}

#[derive(Debug)]
pub(crate) struct SourceDataError(pub &'static str);
impl std::fmt::Display for SourceDataError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for SourceDataError {}

#[derive(Clone)]
pub struct Source {
    client: Client,
    origin: String,
    cooldown: Arc<Mutex<Instant>>,
    fallback: Option<Arc<Fallback>>,
}
struct Fallback {
    legacy: Source,
    active: AtomicBool,
}
impl Source {
    pub fn new() -> Result<Self> {
        Ok(Self::at(KYOTO_ORIGIN)?.with_legacy(Self::at(ORIGIN)?))
    }
    fn with_legacy(mut self, legacy: Source) -> Self {
        self.fallback = Some(Arc::new(Fallback {
            legacy,
            active: AtomicBool::new(false),
        }));
        self
    }
    pub(crate) async fn request<T>(
        &self,
        stop: &Stop,
        on_switch: impl FnOnce(),
        operation: impl AsyncFn(&Source) -> Result<T>,
    ) -> Result<(T, &str)> {
        let Some(fallback) = &self.fallback else {
            return Ok((operation(self).await?, &self.origin));
        };
        if fallback.active.load(Ordering::Relaxed) {
            return Ok((
                operation(&fallback.legacy)
                    .await
                    .context("旧 NICT 下载地址")?,
                &fallback.legacy.origin,
            ));
        }
        match operation(self).await {
            Ok(result) => return Ok((result, &self.origin)),
            Err(error) if status_is(&error, 403) => stop.check()?,
            Err(error) => return Err(error.context("京都大学下载地址")),
        }
        match operation(&fallback.legacy).await {
            Ok(result) => {
                fallback.active.store(true, Ordering::Relaxed);
                on_switch();
                Ok((result, &fallback.legacy.origin))
            }
            Err(error) => Err(error.context("京都大学 HTTP 403，尝试旧 NICT 也失败")),
        }
    }
    fn at(origin: &str) -> Result<Self> {
        let root = reqwest::Url::parse(origin)?;
        Ok(Self {
            client: Client::builder()
                .user_agent(concat!(
                    "LiveEarth/",
                    env!("CARGO_PKG_VERSION"),
                    " (personal satellite wallpaper)"
                ))
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                    if attempt.previous().len() > 3 {
                        attempt.error("源站跳转次数超过 3 次，稍后重试")
                    } else if same_origin_redirect(&root, attempt.url()) {
                        attempt.follow()
                    } else {
                        attempt.error("源站跳转到不受支持的地址，已拒绝跨域或协议变更")
                    }
                }))
                .build()?,
            origin: origin.trim_end_matches('/').into(),
            cooldown: Arc::new(Mutex::new(Instant::now())),
            fallback: None,
        })
    }
    #[cfg(test)]
    pub(crate) fn local(origin: &str) -> Result<Self> {
        anyhow::ensure!(
            origin.starts_with("http://127.0.0.1:"),
            "测试只允许回环地址"
        );
        Self::at(origin)
    }
    #[cfg(test)]
    pub(crate) fn local_with_legacy(primary: &str, legacy: &str) -> Result<Self> {
        Ok(Self::local(primary)?.with_legacy(Self::local(legacy)?))
    }
    pub async fn latest(&self, grid: u32, stop: &Stop) -> Result<Observation> {
        metadata(&self.get("/latest.json", 65536, stop).await?, grid)
            .context(SourceDataError("源站最新观测信息无效"))
    }
    pub async fn tile(&self, frame: &Observation, x: u32, y: u32, stop: &Stop) -> Result<Vec<u8>> {
        self.get(&frame.tile_path(x, y)?, 4 * 1024 * 1024, stop)
            .await
            .with_context(|| format!("分片 ({x},{y})，{}", frame.time))
    }
    pub async fn get(&self, path: &str, limit: usize, stop: &Stop) -> Result<Vec<u8>> {
        let url = format!("{}{path}", self.origin);
        // Sending and reading share one budget. Discard only this response on a broken stream.
        for attempt in 0..3 {
            stop.check()?;
            loop {
                let deadline = *self.cooldown.lock().await;
                if deadline <= Instant::now() {
                    break;
                }
                tokio::select! {
                    _ = stop.cancelled() => bail!("已取消"),
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            }
            let result = tokio::select! {
                _ = stop.cancelled() => bail!("已取消"),
                response = self.read_once(&url, limit, attempt) => response,
            };
            let error = match result {
                Ok(bytes) => return Ok(bytes),
                Err(error) => error,
            };
            if let Some(delay) = error.downcast_ref::<RetryDelay>() {
                if attempt == 2 || delay.0 > 60 {
                    return Err(error);
                }
                let mut until = self.cooldown.lock().await;
                *until = (*until).max(Instant::now() + delay.duration());
            } else if error.is::<reqwest::Error>() {
                if attempt == 2 {
                    return Err(error).context("请求失败，已尝试 3 次");
                }
                self.delay(Duration::from_secs(1 << attempt), stop).await?;
            } else {
                return Err(error);
            }
        }
        bail!("请求重试已用尽")
    }
    async fn read_once(&self, url: &str, limit: usize, attempt: u32) -> Result<Vec<u8>> {
        let mut response = self.client.get(url).send().await?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            let delay = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok().or_else(|| DateHeader::seconds(v)))
                .unwrap_or(2u64 << attempt);
            return Err(anyhow::Error::new(HttpFailure(status.as_u16())).context(RetryDelay(delay)));
        }
        if !status.is_success() {
            return Err(HttpFailure(status.as_u16()).into());
        }
        if response.content_length().is_some_and(|n| n > limit as u64) {
            return Err(SourceDataError("源站响应超过大小限制").into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.context("读取响应失败")? {
            if chunk.len() > limit.saturating_sub(bytes.len()) {
                return Err(SourceDataError("源站响应超过大小限制").into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
    async fn delay(&self, time: Duration, stop: &Stop) -> Result<()> {
        tokio::select! { _ = stop.cancelled() => bail!("已取消"), _ = tokio::time::sleep(time) => Ok(()) }
    }
}
pub(crate) fn status_is(error: &anyhow::Error, status: u16) -> bool {
    error
        .downcast_ref::<HttpFailure>()
        .is_some_and(|failure| failure.0 == status)
}
fn same_origin_redirect(origin: &reqwest::Url, next: &reqwest::Url) -> bool {
    origin.scheme() == next.scheme()
        && origin.host_str() == next.host_str()
        && origin.port_or_known_default() == next.port_or_known_default()
        && next.username().is_empty()
        && next.password().is_none()
}
struct DateHeader;
impl DateHeader {
    fn seconds(value: &str) -> Option<u64> {
        chrono::DateTime::parse_from_rfc2822(value).ok().map(|t| {
            (t.with_timezone(&chrono::Utc) - chrono::Utc::now())
                .num_seconds()
                .max(0) as u64
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redirect_policy_preserves_https_origin_and_port() {
        let root = reqwest::Url::parse("https://example.com/source").unwrap();
        for (url, allowed) in [
            ("https://example.com/next", true),
            ("https://example.com:443/next", true),
            ("http://example.com/next", false),
            ("https://other.example.com/next", false),
            ("https://example.com:444/next", false),
            ("https://user:password@example.com/next", false),
        ] {
            assert_eq!(
                same_origin_redirect(&root, &reqwest::Url::parse(url).unwrap()),
                allowed
            );
        }
    }
}
