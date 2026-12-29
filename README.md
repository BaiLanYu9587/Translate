# 空格翻译 · Rust

面向 Windows 10 / 11 x64 的 Rust 桌面翻译工具。**复制原文 → 聚焦目标输入框 → 连按三次空格**。译文自动复制到剪贴板；启用回填后，只有确认目标和替换范围时才写入输入框。

- 内置 15 种翻译模式，主语言默认中文。输入模式编号切换对方语言和风格，输入 `primary` 查看或切换主语言。
- 支持 OpenAI 兼容接口、Anthropic 和 Gemini，可配置多个模型依次尝试。
- 使用语言检测、会话上下文、内存与 SQLite 缓存，并对译文进行质量检查。
- 支持安全回填，以及在原输入框撤销和重做本次翻译。

[快速开始](#快速开始) · [主语言与翻译方向](#主语言与翻译方向) · [输入框回填](#输入框回填) · [项目架构](#项目架构) · [逐文件索引](#逐文件索引) · [开发与构建](#开发与构建)

## 快速开始

从 [Releases](https://github.com/BaiLanYu9587/Translate/releases/latest) 的 **Assets** 下载 [`space-translate.exe`](https://github.com/BaiLanYu9587/Translate/releases/latest/download/space-translate.exe)。直接运行 EXE，无需解压或安装编译工具。

把 EXE 放到可写的目录并双击。首次启动会生成 `config.toml` 和 `input_boxes.toml`。如果还没配置模型，或配置有误，窗口会保留错误和操作提示：输入 `e` 打开配置，在 `[[providers]]` 中找到对应模型的 `api_key = ""`，把密钥填入引号，保存后输入 `r` 重载。使用默认 Gemini 时，找到 `name = "gemini_provider"` 的那段即可，不用改 API 地址。

如不想把密钥写进文件，保持 `api_key` 为空，在 EXE 目录的 PowerShell 中运行 `.\space-translate.exe key set gemini_provider`，然后在程序中输入 `r`。密钥会存入 Windows 凭据管理器。

复制一段文字，聚焦目标输入框，快速连按三次空格。新安装默认尝试把译文填入空框或替换能确认的原文；不能安全替换时，按 `Ctrl+V` 粘贴译文。纯空白或零宽不可见字符不会发送给模型。

## 配置

交互启动或运行 `init` 都会创建缺失的 `config.toml` 和 `input_boxes.toml`，不覆盖已有文件。`config.toml` 包含模型、模式、提示词、热键、网络、日志和缓存设置；`input_boxes.toml` 管回填授权和撤销。`edit` 或 `edit models` 都打开当前主配置，`settings` 可查看路径。保存后输入 `reload`。非交互启动遇到配置错误会返回失败退出码，不等待输入。

已有的根目录 `config.toml` 优先使用。没有它时，程序也识别 `config/config.toml`；如果只有旧 YAML，会将主配置、模式和模型转换为同目录的 `config/config.toml`，原文件保留。也可手动转换到另一个文件：

```powershell
.\space-translate.exe --config .\config\imported.toml migrate .\config\config.yaml
.\space-translate.exe --config .\config\imported.toml run
```

回填规则从主配置旁的 `input_boxes.toml` 读取。显式指定主配置时，后续命令继续使用同一个 `--config` 路径。可对照[主配置示例](config.example.toml)和[回填规则示例](input_boxes.example.toml)编辑。控制台保存模式、主语言或回填开关时会保留原文件的 UTF-8 BOM 和换行格式。

### 主语言与翻译方向

在控制台输入 `primary` 查看语言列表，输入 `primary ko` 或 `primary 韩语` 切换并保存，`primary zh` 切回中文。也可以在 `config.toml` 顶部（任何 `[表名]` 之前）设置 `primary_language = "zh"`，再输入 `r`。旧配置未填写时使用中文。

- 主语言输入翻成对方语言；其他语言或无法确定语言的输入都以主语言为翻译目标，不用临时换模式。
- 模式 9 保留敬语风格。主语言为中文时，中文译韩文，韩文、英文和日文译中文。主语言改为韩语时，韩文译中文，其他语言译韩文。
- 如果主语言不在所选模式的原语言对中，用该模式的目标语言作对方语言。例如 `primary en` 配合模式 9 即英韩互译。自定义模式遵循同一规则；原来的 `fallback` 不再覆盖全局主语言。
- 主语言切换后会使用对应的会话历史和缓存。中韩聊天里夹杂英文名称、缩写或 `ㅋㅋ` 等语气词时，按主体语言判断方向；明显错误的译文仍会被拒绝。

### 模型与思考参数

每个 `[[providers]]` 定义一个模型。`protocol` 填接口协议（`openai`、`anthropic` 或 `gemini`），不是服务商名称。`api_key`、`key_env` 和 `credential_name` 必须写在 `[providers.params]` 之前；误放进参数表会在加载时被拒绝，不会随请求正文发送。下面以 OpenRouter 的 OpenAI 兼容接口为例：

```toml
[[providers]]
name = "openrouter"
protocol = "openai"
base_url = "https://openrouter.ai/api/v1"
model = "google/gemini-2.5-flash"
api_key = ""

[providers.params]
reasoning = { enabled = false }
temperature = 0.2
```

参数名称以实际服务商和模型为准。OpenAI 兼容接口可配置 `reasoning_effort` 或 `max_completion_tokens`；Gemini 原生协议可配置 `thinking_config = { thinking_budget = 0 }`；Anthropic 原生协议可配置 `thinking = { type = "disabled" }`。不要把不同协议的例子混在同一个模型里。程序管理模型名、消息和流式开关，其他支持的字段按模型发送。

`api_key` 只填密钥原值，不加 `Bearer `。留空时先查可选的 `key_env` 环境变量，再查 `key set <提供商名>` 保存的 Windows 凭据。若配置了相同的 `credential_name`，模型会共用凭据；本地中转与官方接口应使用不同凭据。不要提交含明文密钥的文件。

`base_url` 填服务商给出的 API 地址；例如 OpenAI 兼容基础地址 `https://api.example.com/v1` 会自动补 `/chat/completions`，提供完整接口地址时不重复拼接。如果地址指向本地中转，HTTP 401 时检查中转要求的客户端密钥及它的上游认证；模型名称不会决定请求发往哪家服务。

`[prompt]` 的 `template` 必须保留 `{original_text}`；若需要上下文，也要保留 `{dialogue_history}`。`direction_detection` 默认关闭，开启后用于中日、中韩特殊语言对。控制台输入 `mode 9` 或 `9` 会即时切换并保存 `mode`。

## 输入框回填

全新安装默认开启自动识别。已有 `input_boxes.toml` 不会被覆盖；旧配置缺少规则文件或从 YAML 迁移时，仍按原有授权范围回填。若显示「仅复制译文」，输入 `backfill on` 开启并保存自动识别；`backfill off` 关闭自动识别，显式白名单仍有效。禁用某个应用的规则始终优先。

`edit inputs` 打开主配置旁的 `input_boxes.toml`，`reload inputs` 单独重载，`status` 显示目前的回填策略。加载错误时保留上一组有效规则。自动识别仍会检查焦点、控件类型、应用归属、密码及只读状态和定向写入能力。

```toml
auto_detect = true

# 可选：禁止某个应用回填，即使主配置已授权。
[[app]]
path = 'D:\Apps\FileManager.exe'
deny = true

# 可选：限制某个应用可用的控件类型，也可以加 class_name、automation_id 精确匹配。
[[app]]
path = 'D:\Apps\Editor.exe'
controls = ['edit', 'document']
```

路径须与实际 EXE 绝对路径一致，区分大小写。`auto_detect = false` 时，请在 `input_boxes.toml` 中显式授权要回填的应用。系统无法区分所有第三方应用的正文与重命名框，建议排除文件管理器。程序不会模拟全选、复制、粘贴或发送消息；按下的空格仍由当前应用处理。

复制时，程序在后台确认可写输入框，临时记录复制前后的文本指纹和可用的选区位置，不保存输入框全文。复制末尾一段后，可以直接连按空格，也可以先按右方向键收起选区。原文仍在时，程序只移除能核实为本次新增的空格，不清除原有缩进或尾部空格。原文被覆盖时，必须能核对原位置和前后文才回填；翻译失败时也只在能确认原文被覆盖的情况下恢复。

选区读取较慢时，程序用第一次空格前取得的文本指纹核对改动。复制后在同一输入框内单击收起选区，仍可根据指纹验证原位置。如果原文被空格覆盖，程序会尝试在光标前、末尾或唯一可能的空格处复原原文进行比对，只有整段内容与复制时一致才允许写入。如果复制时焦点还不在输入框内，点击输入框后可以补采集草稿指纹：只替换仍在框内、唯一可定位的原文，只移除能核实为本次新增的空格，不推测已被覆盖的选区。没有可靠选区时，原文匹配会兼容不同换行和连续空白，并保留匹配范围外的原始格式；多处匹配或位置不明时只复制译文，不覆盖整框。

翻译期间可在原输入框内反复单击、移动光标或滚动，不限制点击次数。程序在操作时核对目标，不等翻译结束再用旧坐标判断。回填仍按触发时的位置，不跟随新光标；若写入前再次点击，会重新核对原控件和内容。按键未松开或鼠标操作仍待核实时，最多等 1 秒。点击其他控件、切换焦点后再切回、继续输入、内容变化或无法确认操作位置时，只复制译文。

应用必须支持 UIA `ValuePattern`，只有 `TextPattern`、不提供无障碍接口或跨进程归属无法确认时只复制译文。跨应用控件使用 `SetValue` 提交保留前后文字的新文本；原生 Edit 在通过最后一次授权复查时使用受保护的原生替换路径。两种方式都不保证富文本样式；原生 Edit 在适用时保留应用自身的撤销历史，跨应用 `SetValue` 不保证应用自身的撤销历史不变。

部分编辑器在选区中使用不同的换行符，或在文档末尾额外报告一个段落。程序核对整段文字后才换算位置，不会从实际输入框删除尾部换行。连续打字时可短暂复用同一控件的身份提示，不复用旧选区或内容；触发后仍重新核对焦点、授权和当前值。

## 撤销与重做

看到“在原输入框按 Ctrl+Z 可恢复本次翻译原文”后，直接在该输入框按 `Ctrl+Z` 恢复原文，按 `Ctrl+Y` 恢复译文。即使目标原本是空框，或客户端只报告了触发后的空格，也恢复本次翻译使用的原文，不会清空输入框。局部替换则恢复原选区和前后文字。两种操作都不读取或改写现在的剪贴板。

无需切换到控制台。回填完成后，切到其他窗口或输入框只暂停翻译撤销，不会接管那里的快捷键；在有效期内切回原控件且内容完全未变，仍可撤销或重做。每次都会重新核对真实控件、内容和规则；同一宿主窗口的另一个输入框不能使用原记录。用 `debug on` 可查看回填取消、撤销暂停和失效原因，不记录草稿内容。原生 Edit 在适用时仍会创建系统撤销记录，但程序不执行应用撤销队列里来源不明的操作。

在 `input_boxes.toml` 中设置，保存后输入 `reload inputs`：

```toml
[undo]
enabled = true
max_history = 10
expire_seconds = 300
redo_enabled = true
```

`max_history` 为 1–100，`expire_seconds` 为 1–86400 秒。按下 Ctrl 时会提前核对原控件，按 Z/Y 时若仍未就绪，最多等待 150 毫秒；超时把按键交回原应用，不补写、不直接丢弃有效记录。按键可能被输入法消耗，只有再次确认原框内容完全未变才接管撤销。在原框提交、删除、剪切或粘贴，原控件关闭、重载或过期后，原记录失效。普通复制、全选和移动光标不会单独清空历史。撤销后重新翻译会丢弃旧的重做分支，重做也不会跳过过期版本。记录只保存在内存，重载或退出时清除；关闭功能不会禁用应用自身的撤销。

回填和撤销、重做后，如果客户端仍显示旧值或暂时无法读取，程序只短暂重读，不重复写入。写入后允许 CRLF、LF、CR 换行格式转换，按实际读到的内容核对下一次操作。空格、缩进、标点或其他文字变化不视为换行转换。

## 流程、日志与排查

翻译质量的通过条件由 `quality.translation_quality` 下的两个阈值表控制：`quality_score_thresholds.average` 是最低分（0–1），`quality_issue_count_thresholds.average` 是拒绝译文的问题数下限（正整数）。旧配置可保留 `poor`：分数不得高于 `average`，问题数不得低于 `average`。两个表中的其他字段会报错，不再静默忽略。

- `runtime.retry.attempts` 是每个模型的总尝试次数，包含首次请求，默认 `1`。连接失败、请求超时（包括收到响应头后读取正文超时）、HTTP 408、429 和 5xx 可按配置重试。HTTP 401 不重试当前模型。若请求失败或译文未通过质量检查，程序会尝试下一个已配置模型。
- 剪贴板暂被占用时，后台最多等 2 秒；重新复制会取消旧译文。提交前限时确认旧剪贴板所有者仍有响应；若无响应，不清空剪贴板。退出不等待读取或翻译；若提交已经开始，会提示等待提交或恢复，这一步没有固定退出时限。清空后若取消或写入失败，会尝试恢复原文纯文本，不自动回填；无法恢复富文本、图片或其他格式。
- 启动后直接列出全部翻译模式，`>` 标出当前模式。输入编号（例如 `8` 或 `9`）按回车切换。小窗口会精简提示，模式名称保留完整；窗口放不下时可向上滚动查看。连续切换时原位更新菜单；窗口尺寸变化、出现其他输出或无法核实菜单和输入行时，在下方重新显示，不清屏。
- 自定义模式优先显示 `name`。内置模式仅修改提示词使用的英文名称或默认语言时，保留原有简称；自定义语言名称或风格则按配置显示。
- 直接按回车或输入 `menu`、`modes` 可重看菜单。菜单区分已配置与缺少密钥的模型；输入 `s` 查看最近的验证结果。已配置不代表 API 已通过验证。`e` 编辑主配置，`r` 重载配置，`?` 或 `？` 查看全部命令，`q` 退出。模式编号支持全角数字。
- `edit` 打开当前 TOML 配置，保存后输入 `reload`。`check` 会发送测试请求，可能计入模型用量。执行 `clear cache`、`clear context` 或 `clear all` 时须另输 `y` 确认，回车或输入其他命令取消。
- 控制台中的 `check` 和 `network` 在后台运行，不占用翻译引擎；检查期间仍可切模式和退出。同一时间只运行一个诊断。诊断显示的主机名不写入日志。命令行 `network` 在已配置的 TCP 目标全部无法连接时返回失败；这不代表本地网关不可用，API 认证请用 `check` 验证。
- 普通日志显示本地时间（毫秒）、级别、模块、函数和源码行号。同一次翻译、回填及之后的撤销和重做共用任务号，例如 `[T003]`。编号每次启动重新计数。输入 `s` 查看当前日志级别。
- 排查撤销：输入 `debug on`，重新翻译，在原输入框按 `Ctrl+Z`，再输入 `logs 100`，按同一任务号查看回填授权、记录是否建立、失效原因及写入结果。若要查看预检查、控件身份、匹配策略等更细的决策，用 `debug trace`。结束后输入 `debug off`。剪贴板读取和输入框识别可并行，耗时不能直接相加。
- 详细日志同时显示并写入 `logs/app.log`。运行中移走日志文件后，程序会在下次写入时重新创建。`debug` 命令只对本次运行生效，重载后按配置恢复。`[logging]` 的 `level` 可设为 `"info"`、`"debug"` 或 `"trace"`，默认 `"info"`。`detail_max` 默认保留最近 1000 条 DEBUG/TRACE，不占用 INFO 和警告/错误的条数配额。
- 不记录原文、译文、提示词正文、密钥、窗口标题或普通按键。日志在后台写入，输出过慢导致队列满时会跳过部分记录并提示数量。正常退出会等待已排队的日志写完；强制结束进程可能丢失末尾记录。
- 重新复制会中断旧的网络等待和重试，不用等到模型超时。已发送的请求仍可能计费。切换焦点或继续输入只取消回填，不取消复制译文。`hotkey.cooldown_ms` 控制热键冷却（毫秒），`runtime.min_request_interval` 控制请求间隔（秒）。
- 翻译历史和回填授权分别判断。翻译触发时，优先使用 Windows UI Automation 能确认的、包含当前输入框的选中标签或列表项；同一会话重建输入框时可继续复用。否则仅在当前编辑器身份和可区分的窗口标题都可确认时启用历史。通用窗口标题、焦点变化或身份不确定时，本次不使用历史，翻译仍正常进行。不搜索整个控件树，也不读取聊天记录。
- 支持前置计数、明确标注的未读计数（含浏览器标题中间）、带分隔符的输入状态和已识别的账号标题计数。`项目 12`、`账号 2` 及无法判断是不是计数的 `项目 (2)` 保留。不同窗口、账号、会话和模式独立；若应用对多个会话暴露完全相同的可访问身份，Windows 没有通用方法可靠区分，建议在应用标题中显示聊天和账号。
- 排查上下文中断时，输入 `debug on`，按同一任务号查看 `会话编号`、`可用轮数`、`提示词历史轮数`，以及窗口、编辑器、标题范围和语义身份相对上次确认是否变化。编号按实际历史键分配，包含模式维度；编号复用不代表历史仍在。编号仅用于本次运行的诊断，诊断索引淘汰后可能分配新号。不记录标题、账号、原始控件标识或对话内容。
- 新建配置默认只在内存中保留桌面会话历史。旧版配置可能已开启持久化；如不希望继续保存，在 `[storage]` 下设置 `persist_context = false` 并重载。关闭不会自动删除已有记录，也不影响单独的译文缓存。`context_pairs` 限制轮数，`context_max_bytes` 限制发送的历史字节数（`0` 不限），`context_expire_days` 控制历史过期，`0` 表示不过期。
- 仅使用内存历史时，输入 `clear recent` 再输入 `y` 可清除最近一次桌面翻译所属会话及模式的历史；确认时若最近会话已不同，不会删除其他历史。`clear context` 清除全部对话历史，并仅删除能验证归属的历史文件。
- SQLite 默认存放在 `data/translation_cache.db`。缓存按实际提示词、翻译模式和源/目标语言区分，`storage.memory_entries` 和 `storage.disk_entries` 分别限制内存和磁盘条数。`runtime.cache_days` 控制磁盘译文的有效期，`0` 表示不过期。
- 开启 `runtime.cache_auto_save` 后，缓存按 `runtime.cache_write_delay`（秒）和 `runtime.cache_batch_size`（条）在后台写入。`save-cache`、重载和正常退出时会等待已排队的写入；关闭自动保存时仍可手动执行 `save-cache`。
- SQLite 暂时忙碌或磁盘已满时，内存缓存仍可用。故障排除后可用 `save-cache` 立即尝试保存。多个实例共用数据库时，清除缓存也会使其他实例尚未保存的旧条目失效。
- 数据库旁的 `.generation` 文件仅保存清除标记，不含原文或译文。共用数据库的进程通过它同步清除操作，正常的内存命中不查 SQLite。请勿在运行时删除、替换或编辑此文件。如需迁移缓存，请退出所有实例后复制数据库，标记文件会自动重建。
- 翻译时进度环显示在鼠标指针正右侧，圆心与指针尖端水平对齐。右侧空间不足时移到左侧，上下边缘自动避让。尺寸和间距按指针所在显示器的 DPI 缩放。

## 项目架构

项目编译为一个 Windows x64 可执行文件。[`main.rs`](src/main.rs) 解析命令并加载配置。默认的 `run` 启动控制台和桌面监听；`translate` 复用同一个翻译引擎，从参数或标准输入读取原文，向标准输出写入译文，不操作剪贴板。要区分模型问题和回填问题，可以先在 EXE 所在目录运行 `.\space-translate.exe translate "你好"`（未命中缓存时可能计费）。

### 模块架构图

实线表示主要调用或读写关系，虚线表示启动时注入的翻译回调。图中是同一进程内的 Rust 模块，不是独立部署的服务。日志贯穿各模块，为便于阅读只画出它的存储依赖。

```mermaid
flowchart TD
    Main["main · 命令行入口"]
    Config["config / upstream · 配置与迁移"]
    Console["console · 交互会话"]
    Desktop["desktop · Windows 桌面"]
    Engine["engine · 翻译引擎"]
    Diag["diagnostics · 模型与网络检查"]
    Prompt["prompt / language · 方向与提示词"]
    Quality["quality · 语言检测与译文评估"]
    Api["api · 请求与响应"]
    Store["store · 缓存与历史"]
    Log["logging · 日志与脱敏"]
    Lock["process_lock · 跨进程互斥"]
    Main --> Config
    Main -->|run| Console
    Main -->|translate| Engine
    Console -->|启动监听| Desktop
    Console -->|切换与重载| Engine
    Console -->|check / network| Diag
    Desktop --> Win["Win32 / UIA · 剪贴板与输入框"]
    Desktop -.->|翻译回调| Engine
    Engine --> Cred["credentials · Windows 凭据"]
    Engine --> Prompt
    Prompt --> Quality
    Engine --> Quality
    Engine --> Api
    Diag -->|check| Api
    Api --> Remote["模型服务或本机网关"]
    Engine --> Store
    Store --> DB["SQLite / 历史文件"]
    Store -->|历史文件| Lock
    Log -->|日志文件| Lock
```

- **命令行与桌面共用引擎。** `console::run` 把 `Engine::translate_shared` 包成回调交给 `desktop::run`。桌面层传入原文、可选的会话范围和取消信号；引擎不接收窗口句柄，也不直接改写输入框。
- **重试与换模型是两层决策。** `api/error.rs` 判断一次失败能否重试；`engine/network.rs` 决定等待、重试或切换模型。`check` 检查模型接口，`network` 探测 TCP 连通性，后者不验证密钥。
- **发现问题时先找边界。** 判断源语言看 `quality/detection.rs`，决定译往哪里看 `prompt.rs`。已拿到译文但没有回填，先看 `desktop/job.rs` 的交付结果，再查规则、焦点与选区，不要先改请求协议。

### 一次桌面翻译

```mermaid
flowchart TD
    A[空格连按触发] --> B[读取剪贴板并记录版本]
    A --> C[核实输入框和会话范围]
    B --> D[判断翻译方向，结合可用历史生成提示词]
    C --> D
    D --> E{缓存命中且复核通过？}
    E -->|是| F[取得译文]
    E -->|否| G[请求候选模型]
    G --> H{响应和译文合格？}
    H -->|是| F
    H -->|否，还有候选| G
    H -->|否，候选耗尽| I[保留剪贴板，仅在能确认原选区被覆盖时恢复原文]
    F --> J{剪贴板仍是原版本？}
    J -->|否| K[保留新内容，不写入输入框]
    J -->|是| L[复制译文]
    L --> M{回填授权、焦点和替换范围仍有效？}
    M -->|是| N[定向写入输入框]
    M -->|否| O[仅复制，允许手动粘贴]
```

**翻译、会话历史和回填分别判断。** 无法确定会话时，本次不携带历史；无法确认输入框时，仍可翻译并复制。重新复制会取消旧请求，而切换焦点主要影响回填，不会把译文写到新窗口。

### 线程与数据边界

- **桌面主线程**处理 Windows 消息、快捷键和进度环。界面事件与后台结果通过通道和[唤醒事件](src/desktop/events.rs)协调，键盘钩子不等待网络响应。
- **翻译与回填线程**由 [`worker.rs`](src/desktop/worker.rs) 启动。`translation-model` 读取剪贴板并调用引擎；`translation-worker` 负责 UI Automation 控件、选区、回填和撤销。预采集尚未完成时，只有对应的就绪通知能唤醒等待中的翻译，旧通知不会触发下一次任务。
- **本地数据**分开管理。`persist_context = false` 停止保存会话历史，也不会自动清理已有磁盘历史；它不关闭 SQLite 翻译缓存。要禁用磁盘译文缓存，在 `[storage]` 设置 `disk_entries = 0`。上传问题报告时，不要附带私有配置、凭据、缓存数据库或 `chat_contexts/`。

## 逐文件索引

以下路径相对仓库根目录，可直接点击或复制给 AI。Rust 的 `src/模块名.rs` 是模块入口，同名目录放子模块；例如 `src/engine.rs` 和 `src/engine/` 是一个模块。表中单列了测试文件，生产文件末尾也可能有 `#[cfg(test)]` 内联测试。修改行为时，先看入口和调用方，再找相应测试。

[启动与配置](#启动与配置) · [控制台](#控制台) · [桌面调度](#桌面调度) · [输入框与剪贴板](#输入框与剪贴板) · [翻译引擎](#翻译引擎) · [语言与质量](#语言与质量) · [模型接口与诊断](#模型接口与诊断) · [缓存与历史](#缓存与历史) · [日志与进程协调](#日志与进程协调) · [测试与隔离环境](#测试与隔离环境) · [构建与仓库文件](#构建与仓库文件)

### 启动与配置

| 文件 | 职责与定位线索 |
|---|---|
| [`src/main.rs`](src/main.rs) | 程序入口。解析 `--config` 和子命令，选择启动、初始化、迁移、单次翻译、诊断或清理路径，统一处理退出码。 |
| [`src/config.rs`](src/config.rs) | 定义 `Config`、`Mode`、热键、进度环、存储等配置类型和默认值；加载 TOML，解析主语言和模式编号。 |
| [`src/config/validate.rs`](src/config/validate.rs) | `Config::validate` 检查阈值范围、模式与提供商名称、热键参数和提示词约束，决定配置能否生效。 |
| [`src/config/persistence.rs`](src/config/persistence.rs) | 选择主配置路径、生成缺失文件、原子保存。修改模式、主语言或开关时只更新目标字段，保留注释、BOM 和换行。 |
| [`src/upstream.rs`](src/upstream.rs) | 把内置默认值和旧 YAML 的主配置、模式、模型转换为当前 `Config`；处理旧字段、协议参数与迁移时的历史策略。 |
| [`src/upstream_defaults.toml`](src/upstream_defaults.toml) | 编译时嵌入的默认配置数据，包括运行参数、语言规则、模式、语气词和候选模型顺序。不是用户运行目录的配置。 |
| [`src/credentials.rs`](src/credentials.rs) | 按提供商或共享凭据名读写、删除 Windows 用户凭据。密钥来源的优先顺序由 `Engine::new` 决定。 |
| [`config.example.toml`](config.example.toml) | 主配置填写示例：主语言、热键、缓存、模型地址、认证和模型扩展参数。新配置的生成逻辑不在此文件。 |
| [`input_boxes.example.toml`](input_boxes.example.toml) | 回填规则示例：自动识别、应用允许或禁止规则、控件筛选、撤销和重做参数。 |

### 控制台

| 文件 | 职责与定位线索 |
|---|---|
| [`src/console.rs`](src/console.rs) | 创建交互会话，启动控制台线程，在主线程进入桌面监听；退出时停止诊断并等待缓存写入。 |
| [`src/console/startup.rs`](src/console/startup.rs) | 配置未就绪时的交互恢复入口。支持编辑、保存主语言或回填开关、重新加载和退出。 |
| [`src/console/command.rs`](src/console/command.rs) | 把一行输入解析为 `Command`；处理编号、别名、开关值、清除目标及确认或取消。 |
| [`src/console/session.rs`](src/console/session.rs) | `Session` 执行命令，更新运行状态，协调保存与重载、后台诊断和清除确认。解析成功但操作不生效时查这里。 |
| [`src/console/menu.rs`](src/console/menu.rs) | 组织模式列表、当前状态、主语言选项、回填提示与帮助文案，决定菜单显示什么。 |
| [`src/console/screen.rs`](src/console/screen.rs) | 测量终端宽度和字符占位，核对旧画面与输入回显，决定原位重绘还是另起一段。 |

### 桌面调度

| 文件 | 职责与定位线索 |
|---|---|
| [`src/desktop.rs`](src/desktop.rs) | Windows 桌面模块入口。定义共享设置、焦点信息、预采集和翻译任务等类型，组装桌面运行环境。 |
| [`src/desktop/hooks.rs`](src/desktop/hooks.rs) | 键鼠与焦点事件入口。识别快捷键、发起预采集，在继续输入或切换目标时使旧授权失效。 |
| [`src/desktop/state.rs`](src/desktop/state.rs) | `Taps` 记录按下、松开、连击间隔和冷却；检查鼠标顶部排除区，汇总整次手势被拦截的原因。 |
| [`src/desktop/events.rs`](src/desktop/events.rs) | 定义桌面消息编号与唤醒事件。`Stop` 协调退出请求和正在提交的剪贴板操作，避免中途退出。 |
| [`src/desktop/message_loop.rs`](src/desktop/message_loop.rs) | 主线程消息循环。分发触发和预采集消息，接收后台结果，处理等待中的手势、进度显示与退出。 |
| [`src/desktop/worker.rs`](src/desktop/worker.rs) | 创建请求线程、UIA 工作线程和消息通道；分派预采集、翻译、撤销任务，将完成或线程退出事件送回主循环。 |
| [`src/desktop/job.rs`](src/desktop/job.rs) | `read_and_translate` 协调剪贴板读取、采集完成和会话等待；`translate_job` 复核授权，决定复制、回填、恢复原文或取消。 |
| [`src/desktop/ring.rs`](src/desktop/ring.rs) | 进度环窗口的绘制、动画定时、显示与隐藏；按显示器 DPI 缩放，并避开屏幕边界。 |

### 输入框与剪贴板

| 文件 | 职责与定位线索 |
|---|---|
| [`src/desktop/clipboard.rs`](src/desktop/clipboard.rs) | 读取 Unicode 文本，核对剪贴板版本和所有者，提交译文；清空后写入失败时尝试恢复纯文本备份。 |
| [`src/desktop/input_rules.rs`](src/desktop/input_rules.rs) | 加载、匹配并保存 `input_boxes.toml`；合并应用授权、禁止规则、自动识别和撤销设置，区分新装与旧配置。 |
| [`src/desktop/edit_target.rs`](src/desktop/edit_target.rs) | UI Automation 客户端。核实控件身份、可写性和应用归属，采集草稿，规划替换范围，选择写入通道并复查结果。 |
| [`src/desktop/selection.rs`](src/desktop/selection.rs) | `Snapshot` 记录选区与周边指纹，处理换行位置差异，定位仍存在或已被触发空格覆盖的原选区。 |
| [`src/desktop/native_edit.rs`](src/desktop/native_edit.rs) | 原生 Win32 Edit 专用路径。首个空格前快速核实全选，计算差异范围，限时发送选区替换消息。 |
| [`src/desktop/pointer.rs`](src/desktop/pointer.rs) | 独立观察线程核对鼠标位置和控件身份；`Permit` 与 `Guard` 判断点击、滚动或焦点变化后能否继续写入。 |
| [`src/desktop/context.rs`](src/desktop/context.rs) | 结合窗口生命周期、标题和 UIA 证据确定会话范围，归一化动态计数。它决定历史能否复用，不授予回填权限。 |
| [`src/desktop/undo.rs`](src/desktop/undo.rs) | 管理每次回填的内存版本、有效期和重做分支；处理 `Ctrl+Z`、`Ctrl+Y` 前复核控件、内容与授权。 |

### 翻译引擎

| 文件 | 职责与定位线索 |
|---|---|
| [`src/engine.rs`](src/engine.rs) | `Engine::new` 解析凭据并组装模型、网络、提示词和存储。协调单次与桌面翻译，在 `finish` 中提交缓存及会话历史。 |
| [`src/engine/prepare.rs`](src/engine/prepare.rs) | `prepare` 校验原文、判断方向、选取可用历史、渲染提示词并复核缓存，生成本次请求计划 `Plan`。 |
| [`src/engine/keys.rs`](src/engine/keys.rs) | 生成模式范围、会话键和译文缓存键。主语言切换、历史兼容或不同会话共用错误缓存时查这里。 |
| [`src/engine/network.rs`](src/engine/network.rs) | 处理请求间隔、退避重试、取消和候选模型切换；把响应交给质量模块，返回首个合格译文。 |

### 语言与质量

| 文件 | 职责与定位线索 |
|---|---|
| [`src/language.rs`](src/language.rs) | 统一主语言列表、显示名、别名与语言代码，区分用户输入和质量规则使用的代码。 |
| [`src/prompt.rs`](src/prompt.rs) | `direction_with_options` 根据主语言、模式和检测结果确定方向与角色；`Compiled` 校验、编译并渲染模板及历史。 |
| [`src/default_prompt.xml`](src/default_prompt.xml) | 内置翻译指令模板。定义模型角色、输出约束、语气和原文等变量的位置；不负责判定语言方向。 |
| [`src/quality.rs`](src/quality.rs) | 提供共享的 `Settings`、默认策略和文字判断辅助函数，包含混合语言、短句、阈值等回归测试。 |
| [`src/quality/policy.rs`](src/quality/policy.rs) | 解析并校验检测权重、语言特征、语言组、语言对和评分阈值，编译匹配规则。 |
| [`src/quality/detection.rs`](src/quality/detection.rs) | 综合文字体系、语言特征、统计检测和提示信息判断源语言，处理短文本与混合文字。 |
| [`src/quality/assessment.rs`](src/quality/assessment.rs) | 清洗模型输出，检查目标文字、残留、重复、长度和标签等问题，按策略评分或拒绝候选译文。 |
| [`src/quality/similarity.rs`](src/quality/similarity.rs) | 规范化比较文本，计算短句和字符片段相似度，辅助识别复述原文或改动不足。 |

### 模型接口与诊断

| 文件 | 职责与定位线索 |
|---|---|
| [`src/api.rs`](src/api.rs) | 校验提供商配置，构造客户端、端点和认证信息，发送 HTTP 请求、限量读取正文并维护模型状态。 |
| [`src/api/request.rs`](src/api/request.rs) | 把同一提示词和扩展参数映射到 OpenAI、Anthropic、Gemini 各自的请求结构，处理参数别名。 |
| [`src/api/response.rs`](src/api/response.rs) | 从三种响应格式提取有效文本，检查结束原因、拒答和异常结构，区分正文与其他内容块。 |
| [`src/api/error.rs`](src/api/error.rs) | 将网络、状态码和读取错误归类为 `RequestError`，标记可重试类别，生成不含原始请求地址的提示。 |
| [`src/diagnostics.rs`](src/diagnostics.rs) | 使用独立配置快照执行模型探测和 TCP 检查，显示配置与验证状态，管理后台诊断的并发和停止。 |

### 缓存与历史

| 文件 | 职责与定位线索 |
|---|---|
| [`src/store.rs`](src/store.rs) | `Store` 初始化存储后端，管理容量与过期策略、定时清理、显式清除及统计。区分译文缓存和会话历史。 |
| [`src/store/cache.rs`](src/store/cache.rs) | 按内存、待写队列、磁盘查找译文；处理正反向缓存、容量淘汰、刷新和内存清除。 |
| [`src/store/history.rs`](src/store/history.rs) | 按会话加载、追加和裁剪对话轮次，区分仅内存、SQLite 和历史文件，处理历史文件的归属校验与清理。 |
| [`src/store/database.rs`](src/store/database.rs) | 打开 SQLite，建表并兼容旧时间戳字段；批量事务写入、容量淘汰及数据库错误分类。 |
| [`src/store/writer.rs`](src/store/writer.rs) | 后台 `translation-cache` 写入队列，控制延迟、批量大小、失败重试及保存和退出时的等待。 |
| [`src/store/epoch.rs`](src/store/epoch.rs) | 以数据库中的清除版本为准，通过 `.generation` 映射文件通知其他实例，使旧缓存及待写数据失效。 |

### 日志与进程协调

| 文件 | 职责与定位线索 |
|---|---|
| [`src/logging.rs`](src/logging.rs) | 日志入口和 `app_log!` 宏。关联任务号、级别与源码位置，协调控制台输出、后台写入和退出刷新。 |
| [`src/logging/file.rs`](src/logging/file.rs) | 管理日志文件句柄、条数配额、备份轮换和末尾读取；外部移走或替换文件后重新打开当前路径。 |
| [`src/logging/redaction.rs`](src/logging/redaction.rs) | `sanitize` 遮蔽地址、认证头、密钥和令牌，处理终端转义序列及控制字符。 |
| [`src/process_lock.rs`](src/process_lock.rs) | 为日志和历史文件提供独立的跨进程锁。Windows 使用命名互斥量，Unix 使用文件锁。 |

### 测试与隔离环境

| 文件 | 覆盖范围 |
|---|---|
| [`src/test_support.rs`](src/test_support.rs) | 共享离线 HTTP 测试工具：创建回环服务、捕获请求头和正文、构造测试提供商、核对连接关闭。 |
| [`src/api/tests.rs`](src/api/tests.rs) | 检查协议参数、认证、请求和响应边界、服务错误及正文超时分类。 |
| [`src/console/tests.rs`](src/console/tests.rs) | 检查命令解析、菜单排版、忙碌时切换、配置保存失败、重载与删除确认。 |
| [`src/engine/tests.rs`](src/engine/tests.rs) | 检查翻译方向、模型回退、重试、取消、上下文隔离、缓存复核与重载后的兼容性。 |
| [`src/store/tests.rs`](src/store/tests.rs) | 检查缓存淘汰、历史过期、多实例清除、数据库忙碌、写入故障和重启恢复。 |
| [`src/desktop/smoke.rs`](src/desktop/smoke.rs) | 检查预采集、工作线程通知、退出、原生剪贴板和进度环。涉及真实桌面的部分用例默认跳过。 |
| [`src/desktop/e2e.rs`](src/desktop/e2e.rs) | 组织桌面端到端场景：原生控件、真实 UIA、模拟输入事件、焦点变化、回填与剪贴板恢复。运行条件见[开发与构建](#开发与构建)。 |
| [`src/desktop/e2e/station.rs`](src/desktop/e2e/station.rs) | 创建并释放专用 Windows 窗口站和桌面，让测试线程使用隔离的剪贴板，拒绝复用已有窗口站。 |
| [`src/desktop/e2e/diagnostics.rs`](src/desktop/e2e/diagnostics.rs) | 测试专用日志接收器。把交付结果关联到已完成任务，并断言日志不泄漏原文、译文或草稿。 |

### 构建与仓库文件

| 文件 | 职责与定位线索 |
|---|---|
| [`Cargo.toml`](Cargo.toml) | Rust 包信息、依赖、Windows API 功能开关及 Release 优化配置。 |
| [`Cargo.lock`](Cargo.lock) | Cargo 锁定的依赖版本和校验信息，供 `--locked` 构建复用。 |
| [`build-release.ps1`](build-release.ps1) | 检查 Windows x64 工具链，准备编译缓存，必要时映射盘符；成功后将 EXE 替换到发布目录。 |
| [`build/gnu-linker.rs`](build/gnu-linker.rs) | GNU 链接器包装程序。把链接参数和 `@` 响应文件里的非 ASCII 缓存路径换成盘符别名，再调用 GCC。 |
| [`.github/workflows/windows-exe.yml`](.github/workflows/windows-exe.yml) | GitHub Actions 构建、版本冒烟检查和 Release 发布；发布前确认 `main` 仍指向本次构建的提交。 |
| [`.gitignore`](.gitignore) | 排除本地配置、凭据文件、数据库、日志、缓存和构建目录。不能清除已经提交的敏感内容。 |
| [`AGENTS.md`](AGENTS.md) | 面向编码助手的项目交付约定：回归验证、构建、缓存保留和提交范围。 |
| [`README.md`](README.md) | 使用说明、排障步骤、架构图与本索引。新增、移动或删除文件时应同步更新对应链接和职责。 |
| [`LICENSE`](LICENSE) | 项目采用的 GNU GPL 第 3 版许可正文，具体许可标识见 `Cargo.toml`。 |

## 开发与构建

推送到 `main` 后，[GitHub Actions 工作流](.github/workflows/windows-exe.yml) 会运行[发布脚本](build-release.ps1)构建 Windows x64 EXE，再用 `--version` 验证启动，通过后自动发布到 Releases。这一步不运行完整回归测试。也可在 **Actions → Windows x64 EXE → Run workflow** 选择 `main` 手动触发。发布时只上传 `space-translate.exe`，不生成 ZIP。

如需从源码在本机构建，使用 PowerShell 7 和 Windows x64 Rust 工具链（GNU 或 MSVC）：

```powershell
pwsh -File .\build-release.ps1
```

脚本将产物放到 `target/release/space-translate.exe`，编译缓存留在 `.cargo-target/`。Windows GNU 工具链遇到中文等非 ASCII 路径时，脚本会临时映射盘符并在结束后解除。编译缓存和 EXE 均不进入 Git。

测试热键流程和退出时的剪贴板恢复：`cargo test desktop::e2e::isolated_ -- --test-threads=1`。测试使用新建的 Windows 窗口站、真实 UI Automation 和独立剪贴板，模拟焦点观测、坐标命中和输入事件，不使用当前桌面。若命名窗口站被拒绝（Win32 5），夹具会请求系统分配新窗口站；若该站已存在（183），测试会停止以免共用剪贴板。此时请在有权创建命名窗口站的独立 Windows 测试会话中运行。正常使用翻译程序无需提升权限。

`dedicated_interactive_hotkey_worker_production_uia` 仅供专用交互会话使用，默认跳过。不要在当前用户桌面运行此测试。

验证真实聊天软件或浏览器的鼠标命中：将 `SPACE_TRANSLATE_E2E_INPUT_HWND` 设为测试窗口句柄（十进制），让可见的输入框保持焦点，运行 `cargo test live_app_pointer_identity -- --ignored`。测试只读取 UIA 控件身份和几何位置，不读取输入框内容、不发送按键、不使用剪贴板。

## 使用限制

短文本、专名或多语言混合句可能被误判。翻译模式决定对方语言和风格，不会排除第三语言；方向异常时先用 `s` 核对主语言和当前模式。窗口或控件不能可靠识别时，程序只复制译文，不强行回填。Windows UI Automation 无法将最后一次内容检查和写入合为一步；若同一输入框恰在两者之间被修改，仍有覆盖新内容的风险。

## 许可证

[GPL-3.0-only](LICENSE)。
