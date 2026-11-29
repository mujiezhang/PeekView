# PeekView 科研查看器验收文档

本文档用于验证 **Markdown 阅读视图**、*斜体*、~~删除线~~、行内代码 `cargo build --release` 以及本地相对路径图片加载。

## 核心指标对比表

| 模块 | 关键特性 | 状态 |
| --- | --- | --- |
| 图片查看 | PNG/JPG/WebP/GIF/BMP/TIFF/SVG 矢量缩放 | 已实现 |
| PDF 阅读 | PDFium 动态渲染 + 中英文精确划词复制 | 已实现 |
| 大表格 | mmap + SIMD 分块索引，几十万行秒开 | 已实现 |

## 任务清单

- [x] 双击单实例热打开 (Named Pipe)
- [x] 右下角实时帧率显示 (120 FPS 目标 / 空闲 0 FPS)
- [x] 本地相对路径图片渲染

## 代码示例

```rust
fn main() {
    println!("Hello PeekView — 中文与代码混排测试");
}
```

## 本地相对路径 SVG 图表

![矢量散点图测试](./chart.svg)

## 本地相对路径 PNG 图表

![单细胞聚类图](./fig1.png)