# 小米互联性能优化提交记录与前后实测对比报告

> **验证日期**：2026-12-31  
> **基线提交**：`b539984`（`main`）→ **目标提交**：`3b1a965`（共 6 个分组提交、64 个代码文件）

本文档记录 2026-12-31 落地的两批性能优化（共 11 项）对应的分组提交、Release 模式前后实测数据、Review 阶段第一性原理根因修复、全量回归结果及尚未覆盖的跨平台/真机实测范围。

---

## 一、提交清单（6 个分组提交）

| 序号 | Commit SHA | 提交标题 | 变更规模 | 对应优化范围 |
| :---: | :--- | :--- | :---: | :--- |
| 1 | `2b98c05` | `perf(sdk): 缓存身份指纹与短 ID 索引并接入 SDK 事件驱动唤醒` | 20 files, `+2871 / -247` | 广播密钥单次索引、可信公钥指纹缓存、`StopWakeGuard` RAII、BLE/Discovery/KCP 事件驱动唤醒 |
| 2 | `8e25c03` | `perf(runtime): 业务循环改事件驱动唤醒并按轮复用广播密钥查询` | 20 files, `+1126 / -97` | `BusinessWake` 主循环事件驱动、重连每轮最多读一次 `adv-keys.json`、`NotifyTrans` 按对端门控、移除全局 `OUTBOUND_WAKERS` |
| 3 | `85c700e` | `perf(file-transfer): 隔离固定端口 Express 入站阻塞写盘并启用流式校验与异步后处理` | 2 files, `+2304 / -140` | 独立阻塞写盘 + 4 MiB 在途反压、流式 SHA-256（0 回读）、`NamedTempFile` 无覆盖原子提交、ACK 后异步动态照片提取 |
| 4 | `6187c29` | `perf(mirror): 并行初始化投屏解码与窗口、补齐首帧打点并启用 macOS NV12 直采` | 11 files, `+1008 / -133` | 解码器与 WGPU 窗口并行初始化、窗口就绪/首帧分阶段脱敏打点、macOS VideoToolbox NV12 双平面直采与 WGSL 采样 |
| 5 | `be7c48b` | `perf(remote-file): 远程文件搜索输入防抖并改为本地索引先过滤再排序` | 5 files, `+590 / -15` | GPUI 150ms 输入防抖与回车直发、SQLite 本地索引先过滤再部分排序 + 按需回查 Top 500 |
| 6 | `3b1a965` | `perf(windows): 拆分 Dokan 句柄表锁粒度并复用目录枚举属性缓存` | 6 files, `+1791 / -44` | `HandleTable` 全局锁拆为单句柄 `HandleSlot` 锁、`MetadataCache` 复用目录枚举属性与大小写无关失效 |

---

## 二、测试环境与方法

- **宿主机硬件**：Apple M5 / 32 GiB RAM
- **操作系统**：macOS 27.3（Build `26C62`）
- **工具链**：`rustc 1.100.1 (20ddd0171 2026-11-25)`
- **构建配置**：`cargo test --release --locked`（仓库默认 `[profile.release]`：`opt-level = 3`、`lto = "thin"`、`codegen-units = 1`、`strip = "debuginfo"`）
- **测量方法**：在提交完成后的干净 `HEAD` 上，使用一次性同进程 `#[test] #[ignore]` 基准函数（测量完成后即还原，不留在生产或测试源码中）对旧基线路径与新优化路径执行 Release A/B 对照；全部 A/B 用例在计时前先断言输出内容与顺序完全一致。

---

## 三、macOS 真机后台前后实测对比（`/Applications/XiaomiInterconnect.app`）

在 Apple M5 / macOS 27.3 真机上原地部署 `/Applications/XiaomiInterconnect.app`，对照 Debug 优化前基线、Debug 同口径优化后与 Release 原地部署版本的稳态后台开销及 `sample` 热点分布：

| 指标 | Debug 优化前（基线） | Debug 优化后（同口径） | Release 优化后（已原地部署） |
| :--- | :--- | :--- | :--- |
| 进程状态 | `--daemon`（2 路 WLAN，24 线程） | `--daemon`（2 路 WLAN + 投屏服务，31 线程） | `--daemon`（2 路 WLAN + 活跃 `--ui` 0.1% CPU + 实时 `--mirror-window`，29 线程） |
| 稳态 CPU（5 次 2s 采样均值 / 区间） | **32.6%**（26.3% – 35.0%） | **6.9%**（5.1% – 8.8%，降约 **4.7×**） | **3.4%**（1.6% – 3.9%） |
| 空闲唤醒 `IDLEW` | `~82/s` | **`0/s`** | **`0/s`** |
| 内存 RSS / 压缩内存 | `75 MB / 24M` | `— / 19M–22M` | **`57 MB / 19M`** |
| `sample` 关键线程状态 | `local_wifi_info`、`p256`、5ms 轮询占大头 | `local_wifi_info` / `p256` 热点完全消失 | `interconnect-discovery`、`interconnect-ble` **100% 休眠**；`interconnect-wlan-connect`、`xiaomi-sdk-business` **99.9%** 停在内核等待态，栈顶无任何 `≥ 5` 采样的用户态热点 |

---

## 四、优化前后核心对比总表（11 项全覆盖）

### 第一批：减少重复工作与阻塞（6 项）

| 编号 | 优化项 | 优化前（基线机制 / 实测） | 优化后（新机制 / 实测） | 提升幅度 / 变化 | 验证级别 |
| :---: | :--- | :--- | :--- | :--- | :--- |
| **B1-1** | 缓存重连 `adv-keys.json` 读取 | 128 候选每轮读盘解析 128 次；中位 **1.834 ms**/轮（P95 2.668 ms） | 每轮最多加载解析 1 次（无候选不读）；中位 **0.016 ms**/轮（P95 0.024 ms） | **118.03×**（读盘 **128 → 1** 次/轮） | Release A/B 实测 |
| **B1-2** | 远程文件搜索防抖 + 本地索引先过滤再排序 | 连续输入每次均发查询/RPC；5 万条 SQLite 全量排序扫描中位 **50.50–89.66 ms** | 150ms 防抖合并（3 次输入 → 1 次查询，回车立即 1 次）；5 万条先过滤再排序中位 **9.20–14.18 ms** | **3.94× – 8.45×**（中文短词 **8.37× – 8.45×**） | Release A/B + GPUI 回归 |
| **B1-3** | WLAN 会话可信对端公钥校验 | 每轮调用 `public_key_bytes()` 重解析公钥；10,000 次中位 **7.763 ms**（776.3 ns/op，10,000 次解析） | 复用缓存 SHA-256 指纹；10,000 次中位 **0.080 ms**（8.0 ns/op，**0 次解析**） | **97.49×**（公钥解析 **10,000 → 0**） | Release A/B 实测 |
| **B1-4** | 业务主循环事件驱动唤醒 | 100 ms 固定轮询（**10 次/秒 = 600 次/分钟**空醒；本地消息平均 ~50ms / P95 ~95ms） | `BusinessWake` 事件 + 维护截止时间；1000ms 空闲 **0 次**超时空醒，本地投递中位 **70.5 µs**（P95 **944.7 µs**） | 空闲轮询 **100% 消除**；唤醒延迟从 **~95 ms → < 1 ms** | Release 实测 + 并发回归 |
| **B1-5** | Express 固定端口入站写盘隔离 + 流式校验 + 异步后处理 | 共享 Tokio 线程同步写盘（80ms 慢盘直接卡死单 worker ≥80ms）；校验回读整文件；ACK 前同步提取动态照片 | 独立阻塞线程 + 4 MiB 反压，单 worker 5ms 定时抖动中位 **1.785 ms**（max **2.205 ms**）；16 MiB 流式 SHA-256 **758.9 MiB/s**（0 回读）；动态照片 ACK **4.41 ms**（150ms 提取后置，省 **153.58 ms**） | 异步运行时卡顿 **≥80 ms → ≤2.2 ms**；回读 **1 → 0**；ACK 提速 **> 150 ms** | Release 模拟慢盘/回环实测 |
| **B1-6** | Windows Dokan 句柄表细粒度锁 | 全局表锁覆盖远端 I/O，句柄 A 阻塞 200ms 时句柄 B 等待 **≥200,000 µs** | 表锁拆为单句柄 `HandleSlot` 锁，句柄 A 暂停 200ms 期间句柄 B 50 次操作中位 **0.08 µs**（max **1.00 µs**） | 跨句柄阻塞彻底消除（**≥200 ms → ≤1 µs**） | Release 模拟后端实测 |

### 第二批：按瓶颈补齐的事件驱动与图形/缓存优化（5 项）

| 编号 | 优化项 | 优化前（基线机制 / 实测） | 优化后（新机制 / 实测） | 提升幅度 / 变化 | 验证级别 |
| :---: | :--- | :--- | :--- | :--- | :--- |
| **B2-1** | BLE & Discovery Worker 事件驱动 | BLE 10 ms 轮询（~6,000 次/分）；Discovery 100 ms 轮询（~600 次/分） | 事件通知 + 下次过期时间唤醒；300ms 静默窗口 **0 次空醒**，变更/续期/过期/停止即时响应 | 静默空醒 **100% 消除** | Release 确定性回归 |
| **B2-2** | WLAN KCP 事件驱动等待 | 5 ms 固定休眠轮询（**~200 次/秒**） | `KcpWaitWake`（Unix `pipe+poll` / Windows `WSAEventSelect`）；1000ms 静默仅 **1 次**唤醒；入站 UDP 中位 **0.053 ms**（P95 0.082 ms），`notify` 中位 **0.022 ms**（P95 0.051 ms） | 静默唤醒 **~200 → 1 次/秒（-99.5%）** | Release 回环实测（Unix） |
| **B2-3** | 投屏解码与窗口并行初始化 + 首帧打点 | 解码器与窗口串行初始化；缺少 `window_ready` 与 `first_valid_video_frame` 分阶段打点 | 并行初始化（理论启动时间由 `T_dec + T_win` 降为 `max(T_dec, T_win)`），补齐脱敏分阶段遥测与失败归因 | 并行启动 + 可观测性闭环 | Release 单元测试（真机待测） |
| **B2-4** | macOS VideoToolbox NV12 双平面直采 | 每帧 CPU 执行 `nv12_planes_to_yuv420p` UV 解交织；1080×2400 中位 **184.8 µs/帧**（11.09 ms/s @60fps） | `nv12_planes_to_frame` 直接拷贝 NV12 + GPU WGSL 双平面采样；中位 **155.7 µs/帧**（9.34 ms/s @60fps），像素级逐点一致 | CPU 拷贝提速 **1.19×**，并减少 GPU U/V 分离纹理上传 | Release A/B + Metal/WGPU 像素一致性测试 |
| **B2-5** | Windows Dokan 目录枚举属性缓存 | `FindFiles` 后每次 `GetFileInformation` 均触发远端 SMB `stat`（100 文件 = **100 次 `stat`**） | `MetadataCache` 复用枚举属性（写/截断/改名/删/卸载大小写无关失效）；100 文件 **0 次 `stat`**（本地模拟 **159.9 µs → 30.1 µs**） | 重复 `stat` **100 → 0（-100%）**；本地模拟 **5.32×** | Release 模拟后端实测 |

---

## 五、Release 定量微基准原始明细

### A. Apple M5 Release 定量微基准（优化实施期同口径对照）

以下为优化实施期在 Apple M5 上通过独立 Release 微基准采集的对照数据（含 25/50/0 命中磁盘 SQLite、`contains_verified_peer` 热路径及 `1080×2400` / `1200×2670` 双分辨率 120 帧 NV12 拷贝）：

| 场景 | 优化前 | 优化后 | 提升倍数 |
| :--- | :---: | :---: | :---: |
| 50,000 行磁盘 SQLite 搜索 `"报告单"`（25 命中，15 次中位数） | 32.05 ms | **8.06 ms** | **3.97×** |
| 50,000 行磁盘 SQLite 搜索 `"照片"`（50 命中，15 次中位数） | 20.87 ms | **7.94 ms** | **2.63×** |
| 50,000 行磁盘 SQLite 搜索无命中（0 命中，15 次中位数） | 31.71 ms | **7.96 ms** | **3.98×** |
| 10,000 次对端公钥校验（`contains_verified_peer` 热路径） | 1.93 ms（0.19 µs/op） | **0.089 ms（0.0089 µs/op）** | **21.7×** |
| NV12 120 帧单帧拷贝中位数（1080×2400，64B 对齐 stride） | 775.3 µs | **247.5 µs** | **3.13×** |
| NV12 120 帧单帧拷贝中位数（1200×2670，64B 对齐 stride） | 1006.7 µs | **347.1 µs** | **2.90×** |

### B. 提交后 `HEAD (3b1a965)` 同进程 Release 复测明细

在最终 6 个提交（含全部 Review P0/P1/P2 修复）上使用同进程 `cargo test --release --locked` 复测（因数据集路径长度、命中数 60/250/300/500、公钥重解析路径及每轮帧数 60 帧与上表口径不同，两组数据分别完整保留）：

### 1. `adv-keys.json` 128 候选查询（50 轮，含 16 条远端记录与短 ID 冲突）
- 基线（每候选读盘）：中位 `1.834 ms`，P95 `2.668 ms`，区间 `1.686 .. 2.951 ms`，每轮读盘 `128` 次
- 优化（单轮加载 + 内存查询）：中位 `0.016 ms`，P95 `0.024 ms`，区间 `0.014 .. 0.083 ms`，每轮读盘 `1` 次
- 加速比：**`118.03×`**，全部 128 候选返回结果逐项一致

### 2. `TrustedPeerStore` 可信对端校验（15 轮 × 10,000 次）
- 旧路径（每次 `public_key_bytes()` 解析公钥）：中位 `7.763 ms`（`776.3 ns/op`），P95 `9.561 ms`，区间 `7.485 .. 9.561 ms`，公钥解析 `10,000` 次/轮
- 中间路径（`contains_verified_peer`，库内缓存指纹、每次哈希输入公钥）：中位 `0.410 ms`（`41.0 ns/op`），公钥解析 `0` 次/轮
- 新路径（`contains_verified_peer_with_fingerprint`，会话预计算指纹 + 库内指纹）：中位 `0.080 ms`（`8.0 ns/op`），P95 `0.185 ms`，区间 `0.075 .. 0.185 ms`，公钥解析 `0` 次/轮
- 加速比：相对旧解析路径 **`97.49×`**，相对每轮哈希路径 **`5.15×`**

### 3. 远程文件 50,000 条磁盘 SQLite 索引搜索（各 15 轮，先断言与基线结果完全一致）

| 查询词 | 命中数 | 基线中位 (ms) | 基线 P95 (ms) | 基线区间 (ms) | 优化中位 (ms) | 优化 P95 (ms) | 优化区间 (ms) | 加速比 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `"报告单"` | 60 | 77.00 | 150.54 | 54.35–150.54 | **9.20** | 14.62 | 5.76–14.62 | **8.37×** |
| `"照片"` | 250 | 89.66 | 135.34 | 61.39–135.34 | **10.61** | 20.42 | 5.82–20.42 | **8.45×** |
| `"report"` | 300 | 74.72 | 117.68 | 62.94–117.68 | **14.18** | 22.78 | 9.49–22.78 | **5.27×** |
| `"bulk_"` | 500（截断） | 50.50 | 122.59 | 41.71–122.59 | **12.81** | 21.59 | 7.75–21.59 | **3.94×** |
| `"不存在的关键词_xyz"` | 0 | 84.89 | 226.25 | 60.52–226.25 | **11.88** | 28.63 | 5.99–28.63 | **7.14×** |

### 4. 业务循环与 KCP 事件驱动唤醒
- **业务循环**：
  - 1,000 ms 静默窗口超时空醒：`0` 次（基线 100 ms 轮询为 `10` 次/秒 = `600` 次/分钟）
  - 50 次本地事件/命令投递到领取延迟：中位 `70.5 µs`，P95 `944.7 µs`，最大 `1,611.8 µs`
  - 停止信号唤醒并退出：`204.5 µs`
- **WLAN KCP**：
  - 1,000 ms 静默窗口唤醒：`1` 次（基线 5 ms 轮询约 `200` 次）
  - 入站 UDP 唤醒延迟（20 样本）：中位 `0.053 ms`，P95/最大 `0.082 ms`
  - 外部 `notify()` 唤醒延迟（20 样本）：中位 `0.022 ms`，P95/最大 `0.051 ms`

### 5. Express TCP 接收路径
- **慢盘隔离（单 worker Tokio 运行时，每 512 KiB 写盘延迟 80 ms，总计 6 MiB）**：
  - 并发 5 ms 定时任务抖动（20 样本）：中位 `1.785 ms`，P95/最大 `2.205 ms`（同期同步写盘阻塞 ≥ 80 ms）
  - 观测峰值在途字节：`4,194,304` 字节（严格受限于 `4 MiB` 上限），总完成耗时 `1,014.1 ms`
- **动态照片后处理解耦（模拟 150 ms 提取延迟）**：
  - `StreamRcvEnd` ACK 返回耗时：`4.41 ms`；后台提取完成：`157.99 ms`（ACK 路径节省 `153.58 ms`）
- **顺序 16 MiB 流式 SHA-256 校验**：
  - 端到端完成耗时 `21.08 ms`，吞吐 **`758.9 MiB/s`**，校验回读次数 `0`

### 6. macOS VideoToolbox NV12 与 Dokan 并发/缓存
- **VideoToolbox 1080×2400（10 轮 × 60 帧，64 字节对齐步幅 `1088`）**：
  - 基线 YUV420P 解交织：中位 `184.8 µs/帧`，P95 `241.5 µs/帧`（`11.09 ms/s @60fps`）
  - 优化 NV12 直拷：中位 `155.7 µs/帧`，P95 `209.3 µs/帧`（`9.34 ms/s @60fps`），提速 **`1.19×`**
- **Dokan 句柄表并发**：
  - 句柄 A 暂停 `200 ms` 期间，句柄 B 连续 50 次 `read_at + flush`：中位 `0.08 µs`，P95 `0.17 µs`，最大 `1.00 µs`
- **Dokan 目录属性缓存（100 文件）**：
  - 缓存命中：`0` 次 `stat`，耗时 `30.1 µs`；清空缓存对照：`100` 次 `stat`，耗时 `159.9 µs`（本地模拟 **`5.32×`**）

---

## 六、Review 根因修复与全量验证汇总

提交前已完成一轮第一性原理代码审查与 6 项根因修复（均纳入对应分组提交）：
1. **P0-1**：`StopToken::register_wake` 改为返回 `#[must_use] StopWakeGuard`（RAII 自动注销），消除重复注册泄漏。
2. **P0-2 / P1-2**：`auto_connect_sdk_peers` 提前返回前清理过期记录；`NotifyTransService` 按对端计算截止时间并在 `topic_deliveries` 非空时门控；副引擎 `Business::Notification` 接入 `BusinessWake`。
3. **P0-3**：Windows 端 `KcpWaitWake` 接入原生 `WSACreateEvent` / `WSAEventSelect(FD_READ)` / `WSAWaitForMultipleEvents`；加固 Unix pipe `EINTR` 与先排空再快照顺序。
4. **P1-1 / P2-3**：Express 入站接入 `NamedTempFile` + `persist_noclobber`、流 ID 复用前清理旧取消标记、Finish 阶段取消清理、`active_progress.local_path` 同步及 `DEFAULT_EXPRESS_POSTPROCESS_PERMITS = 2` 后台并发上限。
5. **P2-1**：Dokan `MetadataCache` 统一 Windows 大小写无关路径键、`with_mutating_file` 失败/并发关闭必失效、`HandleTable::take_file_and_path` 等待后重读最新路径与改名状态。
6. **P2-2 + Nit**：移除远程文件全局静态 `OUTBOUND_WAKERS` 改为实例字段；将 `videotoolbox.rs` 中仅测试使用的 `DecodedPixelPlanes` 导入移入 `#[cfg(test)]` 消除构建告警。

### 顺带修复的既有 Release 测试门控问题
- 压测期间发现 `src/gpui_app/workspace.rs` 的 `mod tests` 中有 3 个依赖 GPUI `cx.debug_bounds(...)`（仅在 `debug_assertions` 下生效）的测试未标注 `#[cfg(debug_assertions)]`，其中 `cloud_auth_modal_opens_from_banner_focuses_code_input_and_closes_on_escape` 调用了门控为 `#[cfg(all(test, debug_assertions))]` 的 `CloudStore::seed_auth_notice_for_test`，导致 `cargo test --release --bin xiaomi_interconnect` 编译失败。
- 后续已在 `src/gpui_app/workspace.rs` 为这 3 个依赖 `debug_bounds` 的测试补齐 `#[cfg(debug_assertions)]`，保持与 `authorization.rs` 及仓库其余 GPUI 布局测试的门控不变量一致。

### 验证执行结果
- **全量脚本 `bash scripts/verify.sh`**：全部通过（退出码 `0`）
  - 架构门禁 `scripts/check_arch.sh`、`scripts/packaging/test_linux_target.sh`、`check_dependencies.py` 全部通过
  - `xiaomi_interconnect`：**1,152 passed, 0 failed**
  - `interconnect-core`（默认 + `--all-features`）：**449 + 2 passed, 0 failed**
  - `interconnect-driver-macos`：**39 passed, 0 failed**
  - 新增 9 项回归测试全部通过
- **Windows 交叉编译检查**：`cargo check --locked --manifest-path interconnect-sdk/Cargo.toml -p interconnect-core --target x86_64-pc-windows-msvc --tests` 与 `check_dependencies.py --target x86_64-pc-windows-msvc` 全部通过。

---

## 七、未覆盖范围与待实测项

macOS 真机后台（`--daemon` + `--ui` + 实时 `--mirror-window`）的稳态 CPU、空闲唤醒 `IDLEW`、内存 RSS 与 `sample` 线程休眠热点已由上述实测确认；以下依赖特定宿主机内核或真机专项场景的指标尚未覆盖，需在对应环境补测：
1. **Windows 真实宿主机**：
   - `KcpWaitWake`（`WSAEventSelect` + `WSAWaitForMultipleEvents`）在 Windows 真实网络栈下的长时间空闲 CPU 占用与唤醒延迟。
   - 真实 SMB2 + Dokan 2 虚拟盘在资源管理器中的并发大文件读写吞吐与目录打开耗时。
2. **真实小米手机端到端专项**：
   - 点击投屏到 `window_ready` / `first_valid_video_frame` 首帧提交的真实端到端分阶段耗时。
   - macOS 持续 60fps 真机投屏的画质、帧率与长时音画同步稳定性专项验证。
   - 真机局域网 / 热点下固定端口 Express 大文件与真实动态照片传输的端到端吞吐、内存峰值及取消/断线恢复。
