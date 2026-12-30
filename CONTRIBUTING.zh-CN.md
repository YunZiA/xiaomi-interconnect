# 贡献指南

> [English](CONTRIBUTING.md) | **简体中文**

感谢你为小米互联贡献代码、文档或问题反馈。本文件说明参与项目时需要遵守的流程和约束。终端用户请先查看项目主页 [`README.zh-CN.md`](README.zh-CN.md)。

## 如何开始

1. 先阅读[项目架构说明](docs/architecture.zh-CN.md)，了解桌面应用、后台守护进程、业务服务和互联 SDK 的依赖方向。
2. 按[源码构建与打包指南](docs/build.zh-CN.md)准备对应平台的工具链，并先完成一次本地构建。
3. 从 `main` 创建独立分支。一个分支只处理一个主题，提交信息应能概括每次提交的目的。
4. 修改完成后运行[提交前验证](docs/build.zh-CN.md#调试门禁与手工回归验证)，再创建 Pull Request。

## 提交 Issue

连接、互传或投屏异常应优先在客户端「设置 → 诊断」中导出脱敏后的 `.json.gz` 诊断包，然后前往 [GitHub Issues](https://github.com/YunZiA/xiaomi-interconnect/issues) 提交问题。

Issue 中请包含：

- 问题现象、复现步骤和预期结果；
- 桌面端系统版本和手机公开市场型号及系统版本；
- 是否使用同一小米账号、同一局域网以及蓝牙；
- 脱敏诊断包或相关日志中的稳定错误分类。

请删除序列号、短 ID、DID、MAC、IP、内部 SKU、个人昵称和本地路径等信息后再上传附件。

## 提交 Pull Request

创建 Pull Request 时请在[自查模板](.github/pull_request_template.md)中填写变更说明、验证环境、步骤和结果。涉及界面变化时附上脱敏截图，涉及协议或兼容性变化时链接对应的技术文档或回归测试。

提交前至少完成：

- `bash scripts/verify.sh`，其中包含架构门禁、依赖检查、主应用测试和 SDK 验证；
- 与变更直接相关的定向测试或手工验证；
- `git diff --check`，确认没有空白字符错误；
- 对源码、测试、文档和截图进行隐私脱敏检查。

## 代码与文档贡献规范

1. 新增或修改的源码及文档注释使用中文，聚焦模块职责、对外契约、不变量与边界条件。
2. 可重复、长期有价值的行为优先写成确定性回归测试，注释不能替代测试。
3. 源码、测试、注释、文档和界面截图中禁止出现真实测试设备的身份标识或专有参数，包括真实短 ID、DID、MAC、IP、内部 SKU、个人昵称和本地路径。示例与截图统一使用明显虚构的占位值，实测兼容性说明最多提及公开市场型号名称。
4. 新增功能前先确认目标文件的职责边界。跨协议、跨平台或跨业务的实现应放入匹配的模块，避免继续堆积到大型入口文件。
5. 外部协议或平台行为应尽量链接可追溯的文档、版本或回归记录。尚未验证的推测应明确标注为未验证。

## 验证与实测记录

自动化测试覆盖协议不变量、Mock 硬件和双 Engine 回环。跨设备兼容性和历史实测边界见[互联 SDK 迁移与验收记录](docs/modules/10_sdk_migration.md)以及[日志与诊断](docs/modules/14_logging_and_diagnostics.md)。需要记录设备或系统版本时，只写公开市场型号和系统版本，并注明步骤、结果与验证时间。

## 相关文档

- [项目架构说明](docs/architecture.zh-CN.md)
- [源码构建与打包指南](docs/build.zh-CN.md)
- [核心模块技术实现文档集](docs/modules/README.md)
- [跨平台互联 SDK 文档](interconnect-sdk/README.zh-CN.md)
- [小米连续性底层协议逆向规范](docs/xiaomi_protocol.md)
- [小米连续性线路不变量规范](docs/xiaomi_continuity_wire_invariants.md)
- [进程内服务 API 契约](docs/service_api.md)
- [GPUI 桌面端 UI 架构与模态弹窗规范](docs/ui_architecture_and_modal_invariants.md)
