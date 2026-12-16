<div align="center">
  <img src="assets/icons/icon-02-prism-layers.svg" alt="PeekView Logo" width="84" height="84" />
  <h1>PeekView</h1>
  <p><strong>极速、轻量的 Windows 10/11 原生本地文件查看器与学术阅读工具（Rust）</strong></p>
  <p>
    <a href="https://github.com/mujiezhang/PeekView/releases"><img src="https://img.shields.io/github/v/release/mujiezhang/PeekView?style=flat-square&label=Release" alt="Latest Release" /></a>
    <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D4?style=flat-square&logo=windows" alt="Windows x64" />
    <img src="https://img.shields.io/badge/Built%20with-Rust-DEA584?style=flat-square&logo=rust" alt="Rust" />
    <img src="https://img.shields.io/badge/License-MIT-2EA043?style=flat-square" alt="MIT License" />
  </p>
  <p>用同一个窗口阅读 PDF、Office 文档、图片和文本，也可以把论文与图表并排查看。</p>
  <p><strong><a href="https://github.com/mujiezhang/PeekView/releases/download/v0.3.0/PeekView-v0.3.0-windows-x64.zip">下载 v0.3.0 · Windows x64 便携版</a></strong>　·　<a href="https://github.com/mujiezhang/PeekView/releases/tag/v0.3.0">更新说明与 SHA-256 校验文件</a></p>
</div>

![在护眼主题中并排阅读 PDF 论文和图片](assets/screenshots/split.png)

## v0.3.0 新功能

- **在文件夹里挑选图表**　启用资源管理器缩略图后，SVG 显示图形，PDF 显示第一页。浏览文件夹时无需启动阅读窗口。
- **更快地切换和对照文件**　用 `Ctrl+K` 搜索操作或标签，拖动标签调整顺序，用 `Ctrl+Shift+T` 恢复误关的文件。分屏时可以交换左右窗格，调整窗口大小后保留分屏比例。
- **小窗口也能完整操作**　首页和工具栏会随窗口宽度调整，较少使用的操作收进 `…` 菜单。PDF 侧栏、表格筛选和翻译设置也适配了窄窗口。

<details>
<summary>查看首页与 PDF 工具栏的小窗口对比</summary>

![在 125% 显示缩放下，520 × 360 窗口的界面变化](assets/screenshots/compact.png)

</details>

## 下载与使用

1. 在 **[最新发行版](https://github.com/mujiezhang/PeekView/releases/latest)** 的 Assets 中下载文件名以 `-windows-x64.zip` 结尾的便携包。
2. 完整解压到常用目录，例如 `D:\Tools\PeekView\`。保持 `peekview.exe`、`peekview_thumbnails.dll` 和 `pdfium.dll` 在同一文件夹内。
3. 双击 **`peekview.exe`** 启动，或直接将文件拖进窗口阅读。缩略图和系统打开方式可按需启用。

### 打开后怎么用

- **打开和切换文件**　首页支持按文档、图片、表格或文本选择文件。按 `Ctrl+O` 可多选，也可以把一组文件拖到窗口里。点标签栏的 `+` 继续打开文件。
- **快速找操作**　按 `Ctrl+K` 或 `F1`，输入文件名、路径片段、操作名或快捷键。用 `↑` / `↓` 选择，按 `Enter` 执行，按 `Esc` 关闭。想只找打开的文件，可点「只看标签」。
- **调整阅读空间**　窗口缩小时，部分按钮只显示图标，悬停可看说明，收起的操作在工具栏右侧 `…` 菜单里。按 `F11` 进入全屏，把鼠标移到顶部即可调出工具栏。
- **并排对照**　右键另一个文件标签，选择「与当前文件分屏」。点击窗格切换操作对象，顶部色线标出焦点。拖动中间分隔线调整比例，缩放窗口时会保留这个比例。
- **恢复误关文件**　按 `Ctrl+Shift+T` 逐个重开最近关闭的文件。点击最后一个标签上的关闭按钮会回到首页，可直接选择最近关闭的文件。最多在内存中保留 12 条不同路径，首页显示最近 3 条，退出即清空。

### 在资源管理器中预览 SVG 和 PDF

![资源管理器中的两个 SVG 和一个 PDF，启用前后对比](assets/screenshots/explorer.png)

在解压目录打开 64 位 PowerShell，运行一次以下命令，就能让 Windows 显示 SVG 图形和 PDF 第一页。无需管理员权限，双击文件时仍使用原来的应用。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\thumbnails.ps1
```

- 在资源管理器的「查看」中选中等、大或超大图标。若旧窗口仍显示图标，按 `F5`，并检查文件夹选项中是否勾选了「始终显示图标，从不显示缩略图」。列表和详细信息视图可能只显示小图标。
- 缩略图在本地生成，无需启动 PeekView。脚本保留扩展名已注册的其他缩略图提供程序。对于已关联到 PeekView 的文件，缩略图右下角不再叠加 PeekView 角标。应用图标和全局设置保持原样。
- 自动预览上限为 SVG 32 MiB、PDF 128 MiB，最长边 1024 像素。SVG 不加载外部引用。文件过大、加密、损坏或无法渲染时，Windows 可回退到文件图标。这些限制只适用于缩略图。
- 移动目录后，在新目录重新运行启用命令。只关闭缩略图时，运行 `powershell -NoProfile -ExecutionPolicy Bypass -File .\thumbnails.ps1 -Remove`。删除便携版前也可用此命令取消注册。Windows 可能保留已经缓存的预览。

### 可选：一键添加到系统右键「打开方式」与「默认应用」

如果你想在资源管理器中右键 PDF / 图片 / SVG / Markdown / CSV / TSV / TXT 时直接看到 **PeekView**（甚至将其设为默认查看器），在解压目录右键空白处打开 PowerShell，运行：

```powershell
powershell -ExecutionPolicy Bypass -File .\register_open_with.ps1
```

- 仅写入当前用户注册表（`HKCU`），**无需管理员权限**。完整便携版同时启用上面的缩略图功能。
- 如需同时取消打开方式和缩略图注册，运行 `powershell -ExecutionPolicy Bypass -File .\unregister_open_with.ps1` 即可完整清理。

---

## 核心特性

### 1. PDF 科研论文阅读（基于原生 PDFium）
- **极速冷启动与首屏优先**：后台独立线程渲染，打开多页论文秒出首页。
- **单页 / 双页并排阅读**：一键或按 `1` / `2` 切换单页与双页对照，支持顺/逆时针 90° 旋转。
- **缩放与旋转不变的精准划词**：支持中英文、公式、单页/双页跨页及旋转后的鼠标拖选、双击选词、三击选行与 `Ctrl+C` 复制。
- **侧栏与查找**　按 `Ctrl+B` 展开缩略图与书签，按 `Ctrl+G` 输入页码并回车。手动浏览缩略图时可点定位按钮回到当前页。按 `Ctrl+F` 搜索，点 `Aa` 切换大小写匹配。

### 2. 内置独立双向学术翻译（无需划词/复制，单键即译）
无需安装浏览器扩展或第三方翻译插件，完全内置于 PeekView（原生 Windows WinHTTP 实时流式输出 + 128 条 LRU 本地缓存）；**学术翻译需用户自行配置大模型接口**（见下方配置指南，支持任意 OpenAI 兼容接口）：

- **无需划词、无需复制，单个快捷键即可翻译**：
  - **无选区时**：看论文只需将鼠标移到任意 PDF 段落上，**单按一下 `Ctrl` 键**（按下后直接松开）即可自动识别并高亮整段原文，在段落旁原地弹出流式译文卡（亦支持 `Ctrl+Alt+T`，完全不干扰 `Ctrl+C`、`Ctrl+F`、`Ctrl+W`、`Ctrl+滚轮` 等组合操作）；
  - **有选区时**：划选任意词句后单按 `Ctrl` 或 `Ctrl+Alt+T` 立即翻译所选文本；
  - 译文卡支持自由拖拽定位、`跟随` 恢复自动避让原文、`固定` 图钉、展开 `原文`、一键 `重译`、`复制`、拖拉宽窄与卡片内快捷切换模型。
- **默认智能双向互译（`自动 中↔英`）**：
  - 遇到**英文或其他外文段落**，自动翻译为流畅的**学术简体中文**；
  - 遇到**中文段落**（即使内嵌 `scRNA-seq`、`TP53`、`CD8+ T`、`p < 0.05` 等英文专业符号），自动翻译为地道的**学术英文**；
  - 译文浮窗标题栏提供 **一键 `中→英` / `英→中` 翻转按钮**，中英混排段落可随时瞬间切换方向；
  - 翻译设置支持 4 档策略：`自动 中↔英`（默认）｜`译为中文`｜`译为英文`｜`其他`（自定义任意语种，如 `日本語`、`Français`）。
- **兼容主流大模型与本地模型**：
  - 内置 5 套一键模板：**OpenAI**、**DeepSeek**、**阿里云 DashScope**、**本地 Ollama**、**LM Studio**，并支持任意 OpenAI-compatible 接口；
  - 支持 `/models` 自动拉取模型列表与一键「测试连接」；
  - 本机 / 局域网 / TUN 虚拟网段（如 `127.0.0.1`、`localhost`、`198.18.x.x`）自动直连并绕过系统代理，允许留空 API Key。
- **本地加密与隐私安全**：
  - 配置文件保存在 `%APPDATA%\PeekView\translator.json`（仅存接口地址与模型名，不含密钥）；
  - API Key 加密写入 Windows 系统凭据管理器（`PeekView:translator_api_key:*`），绝不明文落盘。

### 3. 图片与高分辨率科研图表
- 支持 **PNG、JPEG、WebP、GIF（支持动态播放/暂停）、BMP、TIFF、SVG**。
- **SVG 矢量动态重绘**：无论放大多少倍均按当前视口实时矢量渲染，科研矢量图放大细节始终锐利无锯齿。
- **大图分块与智能预取**：超大图 2048px GPU 分块渲染，后台 LRU 预取同目录相邻图片，支持自然排序（`fig1 → fig2 → fig10`）、透明背景棋盘格、`R` 旋转与 `Ctrl+C` 复制图像到剪贴板。

### 4. 纯 Rust 极速高保真 Office 文档查看（PowerPoint / Word / Excel）
- **PowerPoint（`.pptx` / `.ppt`）— 内置 DeckCraft 引擎毫秒秒开**：
  - 采用纯 Rust **[DeckCraft](https://github.com/storytold/deckcraft)** 引擎（无需启动本机 PowerPoint / WPS，**几百毫秒直接渲染出首页**），完整支持幻灯片母版、版式模板、主题配色、渐变与阴影、图表、表格、SmartArt、内嵌图片/矢量图与中英文 HarfRust 精准排版；幻灯片始终保持 100% 原色呈现，支持 2K/4K 原生 HiDPI 锐利渲染。
  - **全屏幻灯片放映（`F5` 从头 / `Shift+F5` 从当前页）**：纯黑影院级铺满全屏，左下角悬停柔和浮现半透明控制条（含计时器、翻页与退出），内置**红色激光笔轨迹（`L`）**、**黑屏/白屏暂停（`B` / `W`）**、**网格概览跳转（`G`）**、**可拖动演讲者备注浮窗（`S`）**及数字键直跳页码。
  - 支持多列**幻灯片概览网格（`G`）**、**导出 2560px 高清 PNG**、可拖拽进度/平移滑动条、左侧缩略图导航（`Ctrl+B`）、演讲者备注栏、鼠标划词复制（`Ctrl+C`）、点击超链接、全文搜索高亮（`Ctrl+F`）及**鼠标悬停单按 `Ctrl` 学术双向翻译**。
- **Word（`.docx` / `.doc`）— 内置 WordCraft 分页排版引擎**：
  - 采用纯 Rust **[WordCraft](https://github.com/storytold/wordcraft)** 引擎（后台解析、完整分页排版与 `vello_cpu` 高速渲染，无需等待本机 Word/WPS，可直接阅读被占用的文档），保留页眉页脚、学术稿件行号、脚注、表格、公式、内嵌图片与中英文字体。
  - 支持**修订与批注气球切换**、**文档字数/汉字/段落/表格/图片统计弹窗**、独立可拖动纵横滑动条（带页码气泡）、单/双页并排对照（`1` / `2`）、适合宽度/整页（`W` / `F`）、左侧目录与页面缩略图（`Ctrl+B`）、导出当前页高清 PNG、原生护眼/夜间纸面主题（保留彩图原色）、精准划词复制（`Ctrl+C`）、全文搜索（`Ctrl+F`）与**悬停单按 `Ctrl` 学术双向翻译**。
  - Word 与 PowerPoint 顶栏均保留**一键「原版对照」**按钮，按需可调用本机 Office / WPS 导出 PDF 缓存对照，随时一键切回极速引擎。
- **Excel / ODS（`.xlsx` / `.xlsm` / `.xlsb` / `.xls` / `.ods`）— 内置 GridCraft 引擎**：
  - 采用纯 Rust **[GridCraft](https://github.com/storytold/gridcraft)** 解析器，真实还原工作表单元格背景/主题色与深浅调色、字体颜色/加粗/字号、边框、对齐方式、精准 Excel 数字/货币/日期/百分比格式（`gridcraft-numfmt`）、合并单元格、真实列宽行高、首行冻结与工作表标签色。
  - 支持**点击列标题数值/自然排序（`▲`/`▼`）**、**实时关键词/指定列筛选栏**、**一键冻结/取消冻结首行**、**自适应列宽（含双击列边界）**、**状态栏实时选区求和/均值/计数统计**、**按当前排序与筛选结果导出 UTF-8 CSV/TSV**、方向键单元格导航、底部多 Sheet 切换、上方公式预览条、可顺滑拖动横纵滑动条（带行列指示气泡）、`Ctrl+C` / `Ctrl+Shift+C` 含首行复制、`Ctrl+F` 搜索与 `Ctrl+G` 跳行。
  - 收起筛选栏会保留结果。点击公式栏右侧的筛选提示可重新展开，点击「重置」清除排序与筛选。`Ctrl+G` 使用原工作表行号，目标行被筛除时会给出提示并保留原选区。

### 5. 超大 TSV / CSV 虚拟化表格
- `memmap2` 零拷贝内存映射 + `memchr` SIMD 后台分块建索引，**数十万行表达矩阵/数据表秒开即看**（前 512 行立即展示，后台无感续扫全表）。
- 支持鼠标单击/拖选单元格、`Ctrl+C` 复制、`Ctrl+Shift+C` 含表头复制、`Ctrl+F` 检索与 `Ctrl+G` 跳行。

### 6. Markdown & TXT 文本阅读
- **Markdown**：默认排版阅读视图（支持标题、表格、代码块、任务列表、本地相对路径图片点击放大），`Ctrl+B` 展开章节目录，`Ctrl+U` 一键切换源码视图。
- **TXT**：自动检测并无乱码解码 `UTF-8 / UTF-8 BOM / GB18030 / GBK / Big5 / UTF-16`，支持 `Alt+Z` 切换自动换行与搜索高亮。

### 7. 现代多标签、左右分屏与三套全局同步主题
- **标签管理**　拖动标签可排序，中键单击可关闭。右键菜单支持复制路径、打开所在文件夹、关闭其他标签和指定对照文件。标签过多时，可在标签栏上滚动或点击右侧的下拉按钮查找文件。
- **左右分屏**　打开两个或更多文件后，按 `Ctrl+\` 切换分屏。点标签栏上的交换按钮可调换左右位置。查找、跳页和缩放作用于当前窗格。
- **状态栏**　默认显示当前文件的阅读信息。点击右下角「运行状态」可查看帧率、内存和打开耗时。
- **三套全局同步主题**：`明亮`（Porcelain Studio）/ `护眼`（Warm Linen & Botanical Sage）/ `夜间`（Obsidian Slate）——顶栏、标题栏（DWM）、PDF 纸面色调、文档与译文浮窗同步切换并自动记忆。

---

## 内置学术翻译配置指南（需自行配置模型，30 秒搞定）

PeekView 不内置任何 API Key，也不绑定特定收费服务；使用内置学术翻译前，需要用户**自行配置任意 OpenAI 兼容的模型接口**。

> [!TIP]
> **推荐模型与高性价比使用方案**：
> - **推荐模型**：优先推荐 **`DeepSeek Flash`**（如 `deepseek-flash`），学术中英互译响应快、术语还原准确，配合流式输出几乎秒出译文。
> - **日常够用方案**：可以通过 **WorkBuddy** 每日签到领取 **100 积分**，再通过 **Magpie** 转发为本地 OpenAI 兼容接口（例如 `http://127.0.0.1:<端口>/v1`）填入 PeekView 中使用——日常阅读英文文献与中英互译完全够用，非常方便。
> - **极简交互**：配置好后阅读 PDF 时**无需划词、无需复制**，将鼠标悬停在目标段落上，**单按一个快捷键（默认单按 `Ctrl`）**即可原地流式翻译。

### 配置步骤

1. 在首页点击「翻译设置」，或按 `Ctrl+K` 搜索「翻译设置」。阅读文件时也可右键点击工具栏的「翻译」按钮。
2. 点击右上角 **`+ 新增接口`**，可直接点选常用模板（如 `DeepSeek`、`OpenAI`、`阿里云 DashScope`、`本地 Ollama`、`LM Studio`），或手动输入自定义 `Base URL`（如 Magpie 本地转发地址 `http://127.0.0.1:<端口>/v1`）。
3. 填写 **`API Key`**（若使用本机转发服务、Ollama 或 LM Studio 等本地地址，通常可直接留空）。
4. 点击 **`获取模型`** 自动拉取可用模型列表，点选你常用的模型（推荐 **`DeepSeek Flash`**），或手动输入模型名称。
5. 确认 **`翻译方向`**（默认为 **`自动 中↔英`**）和 **`触发快捷键`**（默认为 **`单按 Ctrl`**）。
6. 点击左下角 **`测试连接`** 验证通畅后，点击 **`保存`**。
7. 回到任意 PDF 页面，将鼠标悬停在中文或英文段落上，**无需划词与复制，轻按一下 `Ctrl`** 即可体验实时流式双向学术翻译！

---

## 常用快捷键速查

| 作用域 | 快捷键 | 功能说明 |
| --- | --- | --- |
| **全局** | `Ctrl+O` / 拖入文件 | 在新标签页中打开本地文件（支持一次多选/拖入多个文件） |
| **全局** | `Ctrl+K` / `F1` | 搜索已打开的标签、文件路径、操作和快捷键 |
| **全局** | `Ctrl+Shift+T` | 重新打开本次会话中最近关闭的文件 |
| **全局** | `Ctrl+Tab` / `Ctrl+Shift+Tab` / `Ctrl+1~9` | 切换下一个 / 上一个 / 第 N 个文件标签页 |
| **全局** | `Ctrl+\` 或标签栏「左右分屏」 | 开启/退出左右分屏，同时对照查看两个文件 |
| **全局** | `Alt + 滚轮` / `+` / `-` / `Ctrl+0` | 放大 / 缩小 / 恢复默认比例（所有文件类型通用） |
| **全局** | `Ctrl + 滚轮` | 左右水平滚动（所有文件类型通用） |
| **全局** | `Shift + 滚轮` | 上下垂直滚动（所有文件类型通用） |
| **全局** | `I` 或顶栏三段开关 | 全局切换「明亮 / 护眼 / 夜间」外观并自动记忆 |
| **可查找的文件** | `Ctrl+F` / `F3` / `Shift+F3` | 打开或选中查询词 / 下一项 / 上一项，查找时也可用 `Enter` / `Shift+Enter` |
| **文档和表格** | `Ctrl+G` | 选中当前页码或行号，输入目标后按 `Enter` 跳转 |
| **全局** | `F11` / `Esc` | 全屏切换（`Esc` 亦关闭译文卡、设置窗、搜索栏或取消选区） |
| **全局** | `Ctrl+W` / `Alt+F4` | 关闭当前标签（仅剩一个标签时退出窗口） / 直接退出 |
| **标签栏** | 中键或关闭按钮 | 关闭指定标签，最后一个标签关闭后回到首页 |
| **全局** | `Ctrl+Shift+E` | 打开所在文件夹并在资源管理器中定位当前文件 |
| **翻译** | 单按 `Ctrl`（默认）或 `Ctrl+Alt+T` | 翻译当前选区，或无选区时悬停翻译鼠标所在 PDF 段落（中↔英自动互译） |
| **图片** | `←` / `→` 或 `PageUp` / `PageDown` | 按自然排序切换同目录上一张 / 下一张图片 |
| **图片** | `1` / `0` / `F` / 双击 | 原始大小 (100%) / 适应窗口 |
| **图片** | `Ctrl+C` | 复制当前图片（含 SVG / GIF 当前帧）到剪贴板 |
| **图片** | `R` / `Shift+R` / `C` / `Space` | 顺/逆时针旋转 90° / 透明棋盘格 / GIF 播放与暂停 |
| **PDF** | `1` / `2` | 切换「单页」/「双页并排」阅读模式 |
| **PDF** | `Ctrl+B` | 展开/收起侧边栏（缩略图 + PDF 书签目录） |
| **PDF** | 鼠标拖选 / 双击 / 三击 / `Ctrl+C` | 选字 / 选词 / 选行 / 复制（单页、双页、旋转均精准对齐） |
| **PDF** | `W` / `F` / `Ctrl+G` / `R` / `Shift+R` | 适合宽度 / 适合整页 / 跳页 / 顺逆时针旋转 90° |
| **PDF** | `Space+拖动` 或 中键拖动 | 抓手平移页面 |
| **Markdown** | `Ctrl+B` / `Ctrl+U` | 展开/收起章节目录 / 切换原文源码（点击内嵌图可放大查看） |
| **TXT** | `Alt+Z` | 切换自动换行 |
| **TSV / CSV** | 点击或拖动 + `Ctrl+C` / `Ctrl+Shift+C` | 复制单元格/选区 / 含表头复制；`Ctrl+G` 跳至指定行号 |
| **Excel / ODS** | 点击列标题 · 方向键 · `Ctrl+A` / `Ctrl+C` / `Ctrl+Shift+C` / `Ctrl+G` | 列排序 / 实时筛选 / 冻结首行 / 自适应列宽 / 选区统计 / 导出 CSV / 多 Sheet 切换 / `Ctrl+F` 搜索 |
| **Word (.docx / .doc)** | `1`/`2` · `Ctrl+B` · `W`/`F` · `Ctrl+G` · 划词 `Ctrl+C` | 单/双页模式 / 目录与缩略图 / 修订与批注 / 字数统计 / 导出 PNG / 划词复制与悬停单按 `Ctrl` 翻译 |
| **PowerPoint (.pptx / .ppt)** | `F5` / `Shift+F5` · `G` · `L`/`B`/`W`/`S` · `←`/`→`/`Space` | 全屏放映（激光笔/黑屏/白屏/备注浮窗）/ 网格概览 / 导出 PNG / 划词复制 / 悬停单按 `Ctrl` 翻译 / `Ctrl+F` 检索 |

---

## 从源码构建（开发者）

### 环境要求
- **操作系统**：Windows 10 / 11 (x64)
- **Rust 工具链**：`stable`（已验证 `rustc 1.99+`，同时支持 `x86_64-pc-windows-msvc` 与 `x86_64-pc-windows-gnu`）
- 仓库已内置 `third_party/pdfium/bin/pdfium.dll`，`build.rs` 会在编译时自动将其复制到输出目录并嵌入原生应用图标，无需手动配置 PDFium。

### 编译、测试与打包

```powershell
# 1. 克隆仓库
git clone https://github.com/mujiezhang/PeekView.git
cd PeekView

# 2. 运行全部单元测试（含真实中英文 PDF 划词与双向翻译检测测试）
cargo test --workspace --locked

# 3. 编译 Release 版本（自动复制 pdfium.dll 到 target\release\）
cargo build --workspace --release --locked

# 4. 直接运行
.\target\release\peekview.exe
.\target\release\peekview.exe "C:\path\to\paper.pdf"

# 5. 使用 Cargo 工作区版本号打包，压缩包与校验文件保存在 release 目录
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package_release.ps1 -SkipBuild
```

### 自动发布（GitHub Actions）

- [CI](.github/workflows/ci.yml) 在推送到 `main` 或提交拉取请求时运行 Windows 测试和发布构建。
- [Release](.github/workflows/release.yml) 在推送 `v` 开头的版本标签时运行，也支持手动指定标签。标签应与根目录 `Cargo.toml` 中的工作区版本匹配。发布资产包括 Windows x64 便携包和 `SHA256SUMS.txt`。

---

## 项目目录结构

```text
PeekView/
├── Cargo.toml
├── build.rs                       # 自动复制 pdfium.dll 并嵌入 Windows 多分辨率应用图标
├── assets/icons/                  # 应用图标 (.ico / .rc / SVG 设计源文件)
├── assets/home/                   # 首页矢量插画，编译时嵌入程序
├── src/
│   ├── main.rs                    # 入口：QPC 启动计时、Named Pipe 单实例热打开、并行字体与首屏预加载
│   ├── app.rs                     # 窗口生命周期、左右分屏、全局快捷键与阅读器调度
│   ├── app/                       # 首页、操作命令、自适应工具栏、标签栏、查找和快捷操作面板、交互测试
│   ├── theme.rs                   # 明亮 / 护眼 / 夜间三套全局同步设计令牌
│   ├── ui_kit.rs                  # 统一自绘矢量图标与现代控件库（胶囊按钮、分段控件、标签项等）
│   ├── settings.rs                # 主题与浮窗偏好持久化 (%APPDATA%\PeekView\settings.json)
│   ├── ipc.rs                     # Windows Named Pipe 单实例通信与 DWM 深色标题栏
│   ├── perf.rs                    # 帧率与内存统计
│   ├── fonts.rs                   # 并行加载 Windows 系统字体 (Segoe UI / 微软雅黑 / Consolas)
│   ├── encoding.rs                # UTF-8 / BOM / GB18030 / GBK / Big5 / UTF-16 自动检测解码
│   ├── file_kind.rs               # 文件类型识别与同目录自然排序
│   ├── pdf_ffi.rs                 # PDFium 动态 FFI 封装 (libloading)
│   ├── translator/
│   │   ├── mod.rs                 # 悬浮流式译文卡、一键中↔英翻转、快捷模型切换与翻译设置窗
│   │   ├── config.rs              # 独立翻译配置、中英自动语言检测、学术中/英文系统提示词与多接口管理
│   │   ├── client.rs              # 零依赖原生 WinHTTP SSE 流式客户端、本机直连绕代理与 LRU 缓存
│   │   ├── cred.rs                # Windows 凭据管理器加密读写 (PeekView:translator_api_key:*)
│   │   └── hotkey.rs              # 原生 Win32 WndProc 子类化监听单按 Ctrl 与 Ctrl+Alt+T（零全局钩子）
│   └── viewer/
│       ├── pdf.rs                 # PDF 渲染、单/双页、精准划词、段落命中高亮与全文检索
│       ├── image.rs               # 图片 / GIF / SVG 矢量重绘、2048px GPU 分块与 LRU 邻近预取
│       ├── office.rs              # Office 统一视图壳（默认 WordCraft/DeckCraft 极速引擎 + 可选原版导出对照）
│       ├── spreadsheet.rs         # 纯 Rust Excel / ODS 多工作表查看器 (GridCraft：样式/合并单元格/数字格式)
│       ├── word.rs                # 纯 Rust Word (.docx/.doc) 分页排版与高亮划词阅读器 (WordCraft + vello_cpu)
│       ├── slides.rs              # 纯 Rust PowerPoint (.pptx/.ppt) 母版模板与高 DPI 幻灯片查看器 (DeckCraft)
│       ├── table.rs               # 大 TSV/CSV 内存映射虚拟化表格与 SIMD 后台索引
│       ├── text.rs                # 大 TXT 流式查看与自动换行
│       └── markdown.rs            # Markdown 富文本阅读视图、目录大纲与原文切换
├── thumbnails/src/                # Windows Shell 缩略图组件、流读取与首页渲染
├── third_party/pdfium/            # PDFium Windows x64 预编译库与开源许可文件
├── scripts/
│   ├── thumbnails.ps1             # 为当前用户启用或取消资源管理器预览
│   ├── register_open_with.ps1     # 注册到右键「打开方式」与「默认应用」（HKCU，免管理员）
│   ├── unregister_open_with.ps1   # 完整移除系统注册项
│   └── package_release.ps1        # 一键打包绿色版 Release ZIP 与 SHA256 校验文件
└── .github/workflows/             # CI 测试与 Tag 自动发布工作流
```

---

## 数据存储与隐私说明

PeekView 是一款完全本地运行的桌面软件，**不含任何遥测、统计或广告**：
- 界面偏好（主题、译文卡宽度与位置）：`%APPDATA%\PeekView\settings.json`
- 翻译接口列表与常用模型（不含密钥）：`%APPDATA%\PeekView\translator.json`
- 翻译 API Key：加密保存在 **Windows 凭据管理器**（凭据名 `PeekView:translator_api_key*`）
- 仅在你主动触发翻译、获取模型或测试连接时，向你自行配置的大模型接口发送对应段落文本。

---

## 开源协议与致谢

- **开源协议**：本项目源码采用 **[MIT License](LICENSE)** 开源。
- **开源项目参考**：本项目在启动速度优化、快速文件切换、以鼠标为中心的缩放交互以及极简窗口布局等方面，参考了 **[ImageGlass](https://github.com/d2phap/ImageGlass)**、**[Winc](https://github.com/DEEIX-AI/Winc)** 等优秀开源软件及成熟社区实践，特此致谢。
- **AI 协作开发**：本项目基于 **Gemini 4 Neon** 完成。
- **底层引擎与依赖**：PDF 渲染基于 **[PDFium](https://pdfium.googlesource.com/pdfium/)**（[bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries)）；纯 Rust Office 引擎基于 **[DeckCraft](https://github.com/storytold/deckcraft)**、**[WordCraft](https://github.com/storytold/wordcraft)** 与 **[GridCraft](https://github.com/storytold/gridcraft)**（MIT OR Apache-2.0），完整第三方开源组件许可请参见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
