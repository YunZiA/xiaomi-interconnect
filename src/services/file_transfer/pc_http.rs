//! 旧版 PC 小米互传 HTTP API（`/api/1.0/*`）与 netty 推送端点
//! （`/download`、`/thumbnail`、`/websocket`）。
//!
//! 协议细节还原自 `com.miui.mishare.connectivity`：
//! * `pc/send/b.java` — `fileinfo`(1)、`file`(2)、`report`(3)、
//!   `taskcomplete`(4)、`fileverify`(5)。所有请求均需携带与当前活跃任务匹配的
//!   `user` 和 `task` 查询参数，否则返回 `NOT_FOUND_TASK(3)`；`file` 还需提供 `id`。
//! * `p079n1.a` 状态码（`{"status": n, "data": {"reason": …}}`）。
//! * `pc/model/{a,b,d,e,g}.java` — 响应信封 `{status, data}`、
//!   `fileinfo` 载荷 `{version:"1", data:[{name,size,id,md5,type,path}]}`、
//!   `taskcomplete` 载荷 `{action, nexttaskid, nexttaskfilecnt}`。
//! * `D1/l.java` — netty `/download?taskId=…`、`/thumbnail?taskId=…`
//!   （`application/octet-stream`）与 `/websocket` 进度帧
//!   （`{status, taskId, type, …}`，type 2 = 错误，3 = 取消）。
//!
//! WebSocket 帧类型 0/1/4（开始/进度/完成）根据上下文 JSON 构造逻辑推断；
//! 两种错误类型（2/3）在反编译处理器中明确出现。

mod archive;
mod http;
mod model;
mod push;
mod routes;
mod websocket;

pub use http::{PcHttpRequest, write_response};
#[cfg(test)]
pub use http::PcHttpResponse;
pub use model::*;
pub use push::PcPushClient;
pub use routes::route;
pub use websocket::*;
