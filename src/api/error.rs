use reqwest::StatusCode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestError {
    MissingKey,
    Http {
        status: StatusCode,
        loopback: bool,
        has_key: bool,
    },
    Timeout,
    Connect,
    Transport,
    Read,
}

impl RequestError {
    pub(crate) fn retryable(&self) -> bool {
        match self {
            Self::Timeout | Self::Connect => true,
            Self::Http { status, .. } => {
                matches!(*status, StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS)
                    || status.is_server_error()
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match *self {
            Self::MissingKey => "未配置 API 密钥，未向远程提供商发送文本；请设置 api_key",
            Self::Timeout => "翻译请求超时；请检查网络或代理、服务负载和超时设置",
            Self::Connect => "无法连接翻译服务；请检查 base_url、网络或代理，本机服务请确认已启动",
            Self::Transport => "翻译请求失败；请检查端点协议、网络和代理设置",
            Self::Read => "读取翻译服务响应失败；请检查网络、代理和服务状态",
            Self::Http { status, loopback, has_key } => {
                write!(f, "翻译服务返回 HTTP {}：", status.as_u16())?;
                match status {
                    StatusCode::UNAUTHORIZED if loopback && !has_key =>
                        "未向本机网关发送密钥；如网关要求鉴权，请设置对应提供商的 api_key，否则请检查网关的上游认证",
                    StatusCode::UNAUTHORIZED if loopback =>
                        "已向本机网关发送密钥；请核对对应提供商的 api_key 及网关使用的上游凭据",
                    StatusCode::UNAUTHORIZED =>
                        "服务拒绝认证；请检查对应提供商的 api_key（或环境变量、凭据）是否正确且有效",
                    StatusCode::PAYMENT_REQUIRED =>
                        "服务要求付费；请检查账号余额、账单和服务商限制",
                    StatusCode::FORBIDDEN =>
                        "访问被拒绝；请检查 API 密钥权限、账户及模型访问权限",
                    StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY =>
                        "请求参数被拒绝；请检查协议、模型和 params 设置",
                    StatusCode::NOT_FOUND => "端点或模型不存在；请检查 base_url、协议和模型名称",
                    StatusCode::PROXY_AUTHENTICATION_REQUIRED => "代理要求认证；请检查代理配置",
                    StatusCode::REQUEST_TIMEOUT => "服务等待请求超时；请检查网络或稍后重试",
                    StatusCode::TOO_MANY_REQUESTS => "请求受限；请检查配额、账单或降低请求频率",
                    status if status.is_redirection() => "不跟随重定向；请将 base_url 指向实际 API 端点",
                    status if status.is_server_error() => "服务或网关异常；请检查服务状态或稍后重试",
                    _ => "请求未成功；请检查端点、协议和服务状态",
                }
            }
        };
        f.write_str(message)
    }
}

impl std::error::Error for RequestError {}

pub(super) fn network_error(error: reqwest::Error) -> anyhow::Error {
    // reqwest 原始错误可能包含完整 URL；不把它加入错误链。
    let error = if error.is_timeout() {
        RequestError::Timeout
    } else if error.is_connect() {
        RequestError::Connect
    } else {
        RequestError::Transport
    };
    app_log!(debug, "服务请求失败：{error}，可重试={}", error.retryable());
    error.into()
}
