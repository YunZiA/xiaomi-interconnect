/// 引擎运行代次的生命周期状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineState {
    /// 尚未启动任何运行代次。
    Created,
    /// 正在准备本代次资源。
    Starting,
    /// 当前代次已提交，正在提供服务。
    Running,
    /// 正在清理当前代次资源。
    Stopping,
    /// 无活动运行代次，可以重新启动。
    Stopped,
}
