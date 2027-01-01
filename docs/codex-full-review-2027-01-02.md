# Codex 全面审查报告：muse-pc 执行器（2027-01-02）

陈老板要求 Codex CLI 全面审查 muse-pc 仓库代码（之前 Muse 写的执行器）。2027-01-02 由 Codex CLI（gpt-6.1-terra，只读沙箱，静态审查，未改代码、未跑测试）审查 PC 克隆后出具。仓库 Issues 已禁用，故以本文档存档。

审查范围：审批逻辑 tiers、EXEC/文件/GUI 权限边界、审计、协议、中继、安全漏洞。model.infer 已单独审查修复（PR #2），本次简要确认。

分级映射：P1 = 严重+高（第 1-7 项），P2 = 中（第 8-12 项）。以下为 Codex 审查原文。

---

审查结论：**当前代码不宜将“配对、暂停和断线恢复”视为可靠的安全边界。** 最严重的问题是持有中继令牌的人可以冒充设备并替换客户端信任关系；此外，暂停后的待审批操作仍可能执行，模型推理请求也遗漏了签名检查。

本次为静态审查，未修改文件、未执行 Git 操作；由于测试可能写入构建产物或临时文件，未运行测试，也未对真实部署和 Windows 行为做动态验证。

1. **严重｜可冒充设备并替换配对客户端。** [cloud-relay/src/index.ts](C:/Users/cz312/muse-pc-fix/cloud-relay/src/index.ts:277) 只在设备主动提供公钥时比较公钥，允许省略；即使提供，代码也没有验证私钥持有权。持有共享 `RELAY_TOKEN` 且知道 `link_id` 的人可冒充设备、设置自己知道的配对码，再以客户端重新配对，替换客户端公钥；真实设备重连后会接受中继下发的新公钥。Rust 开发中继也有相同模式。应要求设备证明私钥持有权，并保护客户端信任变更。

2. **严重｜配对后，令牌持有者仍能旁听所有返回内容。** [cloud-relay/src/index.ts](C:/Users/cz312/muse-pc-fix/cloud-relay/src/index.ts:338) 在房间已配对后允许仅持有令牌的客户端连接；[转发逻辑](C:/Users/cz312/muse-pc-fix/cloud-relay/src/index.ts:435) 将设备消息广播给所有客户端，而不验证连接方持有已配对私钥。文件内容、命令输出、截图和审批信息因此可能泄露。请求签名不能保护返回流。

3. **高｜暂停不能阻止已等待审批的请求，也不能停止正在执行的任务。** [device.rs](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/device.rs:569) 只在进入审批前检查暂停；审批通过后直接返回成功，[执行路径](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/device.rs:1214) 随即启动命令。用户先暂停、后批准原有请求时，操作仍会发生。暂停设置也只是改变状态，已运行进程及批量输入不会因此取消。应明确暂停语义，并在审批后、实际执行前及批处理期间重新检查。

4. **高｜模型推理遗漏签名门禁。** [device.rs](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/device.rs:2152) 的请求类型检查包含其他操作，却遗漏 `ModelInfer`。因此客户端公钥已固定时，持有中继令牌的连接仍可发送未签名的模型请求；该能力默认允许。应将其纳入统一鉴权，并检查未来新增消息是否默认拒绝。

5. **高｜合法签名消息可以重复执行。** [device.rs](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/device.rs:906) 验证签名后直接处理载荷，没有使用一次性编号、序列或去重记录。能够取得已签名消息的中继或连接方可以重放命令、写文件和审批决定；权限为“允许”的操作尤其直接。应为有副作用的请求提供持久化的防重放机制。

6. **高｜短命令超时只杀死外层进程。** [exec.rs](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/exec.rs:91) 超时只调用 `child.kill()`；Windows 下该进程是 `cmd /C`，其启动的子进程可能继续运行。长任务路径已有进程树处理，短命令路径没有复用。结果是接口报告超时后，实际工作仍可能继续。

7. **高｜中继离线队列可能静默丢失或延迟执行操作。** [cloud-relay/src/index.ts](C:/Users/cz312/muse-pc-fix/cloud-relay/src/index.ts:316) 在发送前删除队列，发送失败也不恢复；[队列满时](C:/Users/cz312/muse-pc-fix/cloud-relay/src/index.ts:445) 静默丢弃最旧请求。相反，尚未过期的旧请求也会在设备重连时执行，代码未建立执行确认或请求有效期。应加入确认、过期时间和明确的失败反馈。

8. **中｜文件影子备份不能保证每次修改可恢复。** [files.rs](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/files.rs:86) 以毫秒时间戳和路径生成备份名，快速或并发写入同一文件可能覆盖备份；读取旧内容、备份和写入目标也没有针对同一路径串行化，目标写入并非原子替换。应使用唯一备份标识、串行化同一目标的写入，并采用原子替换。

9. **中｜MCP 调用可能重复产生副作用或让所有 MCP 服务卡住。** [mcp.rs](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/mcp.rs:95) 等待响应没有超时；[请求逻辑](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/mcp.rs:126) 持有覆盖所有服务的同一把锁，异常时还会重试一次。服务执行成功但响应中断时，写入或其他有副作用的工具可能被调用两次。应按服务隔离锁、设置超时，并仅对明确可重试的操作重试。

10. **中｜审计和配置持久化失败会被忽略。** 多处调用忽略审计写入错误，例如 [device.rs](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/device.rs:1218)；[权限设置保存](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/device.rs:481) 也忽略写入结果。磁盘满或权限异常时，操作仍可能执行但缺少审计记录；界面显示更改成功，重启后权限却恢复旧值。应向界面报告失败，并明确需要审计时的失败策略。

11. **中｜异常签名文本可能使连接运行任务崩溃。** [keys.rs](C:/Users/cz312/muse-pc-fix/app/crates/link-core/src/keys.rs:12) 按字节偏移切片字符串，却未先确认输入为 ASCII 十六进制。包含多字节字符且切片跨字符边界的签名或公钥会触发 panic；签名解析发生在设备连接处理路径。应按字节安全解码并拒绝非十六进制输入。

12. **中｜普通安装启动依赖外部环境变量。** [desktop/src/main.rs](C:/Users/cz312/muse-pc-fix/app/crates/desktop/src/main.rs:310) 没有 `MUSE_LINK_TOKEN` 就直接使应用初始化失败，但仓库描述的是独立安装的桌面产品。对未预先配置环境变量的普通用户，界面可能无法启动到可配置状态；这一点需要在实际安装环境验证。

建议修复顺序：先处理 **设备身份与客户端连接鉴权**，再修复 **暂停、签名覆盖和防重放**，随后处理进程树、队列确认和数据恢复。以上结论针对仓库中的实现；是否已部署、实际使用的令牌分发方式和线上配置未在本次审查中核实。