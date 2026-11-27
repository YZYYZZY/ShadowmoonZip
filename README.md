# Shadowmoon Zip

> 乱码自动修复，解压前先体检

中文压缩包乱码是老问题：GBK 打包、UTF-8 解，文件名全成问号。这里先识别编码再落盘。

属于 **Shadowmoon** 桌面应用家族。每个应用都能单独使用，接入协作总线后可与其它应用联动 ——
散是满天星，聚是一个整体。

## 功能

- 打开压缩包，先预览内容再决定解到哪
- 文件名编码自动识别，修复 GBK / UTF-8 乱码
- 批量解压、批量压缩
- 进度可见，不卡界面

## 技术栈

- **外壳**：Tauri 2（Windows 原生窗口 + WebView2）
- **前端**：React 19 + TypeScript + Vite
- **后端**：Rust

解压与压缩逻辑在 Rust 侧完成，前端只负责选择与展示。

## 开发

```bash
npm install

npm run dev        # 前端开发服务器，默认 http://localhost:1423
npm run tauri dev  # 启动桌面外壳（会自己拉起上面的 dev server）
```

后端测试：

```bash
cd src-tauri
cargo test
```

## 打包

```bash
npm run tauri build
```

产物在 `src-tauri/target/release/bundle/` 下（NSIS 安装包）。

## 许可

[MIT](LICENSE)
