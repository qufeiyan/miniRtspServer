use linked_hash_map::LinkedHashMap;

use crate::{
    auth::{self, AuthHeaderGenerator},
    connection::Connection,
    handler::{
        DescribeHandler, Handler, NotSupportedHandler, OptionsHandler, PauseHandler, PlayHandler,
        SetupHandler, TeardownHandler,
    },
    request::{self, Method, RtspRequest},
    response::RtspResponse,
};

pub struct Router;

fn header<'a>(req: &'a RtspRequest, name: &str) -> Option<&'a str> {
    req.headers
        .get(name)
        .map(String::as_str)
        .or_else(|| {
            req.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        })
}

impl Router {
    fn get_handler<'a>(
        method: &request::Method,
        connect: &'a Connection,
    ) -> Box<dyn Handler + Send + 'a> {
        match method {
            request::Method::Options => Box::new(OptionsHandler {}),
            request::Method::Describe => {
                let session = connect.get_session();
                let sdp = session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .generare_sdp();
                Box::new(DescribeHandler::new(sdp))
            }
            request::Method::Setup => Box::new(SetupHandler::new(connect.get_session())),
            request::Method::Play => {
                let session = connect.get_session();
                Box::new(PlayHandler::new(session))
            }
            request::Method::Teardown => {
                let session = connect.get_session();
                Box::new(TeardownHandler::new(session))
            }
            request::Method::Pause => Box::new(PauseHandler::new(connect.get_session())),
            // 不支持的方法返回 501，避免 todo!() 直接把连接任务打崩。
            request::Method::Announce | request::Method::Uninitialized => {
                Box::new(NotSupportedHandler)
            }
        }
    }

    fn unauthorized(req: &RtspRequest, mut auth: impl AuthHeaderGenerator) -> RtspResponse<'static> {
        let mut headers: LinkedHashMap<&'static str, String> = LinkedHashMap::new();
        headers.insert("CSeq", header(req, "CSeq").unwrap_or("0").to_string());
        headers.insert("WWW-Authenticate", auth.generate());
        RtspResponse::new("401", Some(headers), None)
    }

    fn error(req: &RtspRequest, status: &'static str) -> RtspResponse<'static> {
        let mut headers: LinkedHashMap<&'static str, String> = LinkedHashMap::new();
        headers.insert("CSeq", header(req, "CSeq").unwrap_or("0").to_string());
        RtspResponse::new(status, Some(headers), None)
    }

    async fn respond(connect: &Connection<'_>, resp: RtspResponse<'_>) {
        let text: String = resp.into();
        let _ = connect.writer().send(text.into_bytes()).await;
    }

    /// 检查请求里的 `Session` 是否属于当前连接。
    ///
    /// 每个 TCP 连接只有一个 Session，其它值一律 454，避免客户端拿任意
    /// Session 字符串操作到别人的会话。
    fn session_matches(req: &RtspRequest, connect: &Connection<'_>) -> bool {
        match header(req, "Session") {
            Some(value) => {
                let id = value.split(';').next().unwrap_or("").trim();
                connect
                    .get_session()
                    .lock()
                    .map(|session| session.session_id == id)
                    .unwrap_or(false)
            }
            // 首次 SETUP 不带 Session：放行。
            None => true,
        }
    }

    pub async fn route(req: RtspRequest, connect: &Connection<'_>) {
        let auth_cfg = connect.auth();
        let method = String::from(&req.method);

        // 认证：OPTIONS 不需要；其余请求必须带合法凭据。
        let mut authorized = req.method == Method::Options;
        if let Some(auth_info) = req.headers.get("Authorization") {
            authorized = match auth::get_auth_type(auth_info) {
                Some(auth::AuthType::Basic(Some((username, password)))) => {
                    username == auth_cfg.username && password == auth_cfg.password
                }
                Some(auth::AuthType::Digest(Some(params))) => auth::validate_digest_response(
                    &params,
                    &method,
                    &auth_cfg.realm,
                    &auth_cfg.password,
                ),
                // 带 Authorization 但解析失败，按认证失败处理并回 401，
                // 而不是旧代码里的 todo!() panic / 静默挂起。
                _ => false,
            };
        }

        if !authorized {
            let authenticator = auth::DigestAuthenticator::new(&auth_cfg.realm, None);
            let resp = Router::unauthorized(&req, authenticator);
            Router::respond(connect, resp).await;
            return;
        }

        // OPTIONS/DESCRIBE 之外的方法需要校验 Session。
        if req.method != Method::Options
            && req.method != Method::Describe
            && !Router::session_matches(&req, connect)
        {
            let resp = Router::error(&req, "454");
            Router::respond(connect, resp).await;
            return;
        }

        let mut handler = Router::get_handler(&req.method, connect);
        let text: String = handler.handle(&req).into();

        // 先入队响应，再启动推流；写任务是 FIFO，响应会先于 RTP 写出。
        if connect.writer().send(text.into_bytes()).await.is_err() {
            return;
        }
        if matches!(req.method, Method::Play) {
            connect
                .get_session()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .play();
        }
    }
}
