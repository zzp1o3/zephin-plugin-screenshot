# 截图（Zephin 插件）

- 插件 ID：`com.zephin.screenshot` · 版本：`1.2.3`
- 从 Zephin 安装：在「插件市场 → 社区下载」粘贴 `https://github.com/zzp1o3/zephin-plugin-screenshot`，或下载本仓库 Latest Release 的 `zephin-plugin-screenshot-1.2.3-windows-x64.zip` 离线安装。

- **截图**：区域/窗口/整屏、延迟、智能自动框选（UI Automation 元素 + 窗口，滚轮切换，Tab 切换元素/窗口模式）、标注（11 种工具 + 放大镜取色 + 撤销重做）、复制/保存/固定
- **录屏**：区域 / 窗口（跟随窗口边框）/ 整屏，MP4 或 GIF，倒计时、暂停/继续/停止控制条与录制区域边框（不录入画面），录制中再按快捷键停止；
  可设置是否录制鼠标指针，以及录屏音频来源（不录制 / 仅系统声音 / 仅麦克风 / 系统声音 + 麦克风，MP4 混流 AAC）
- **滚动长截图**：纵向/横向，自动注入滚轮并实时缩略预览，重叠行/列拼接；完成后小窗提供复制/保存/固定

## 快捷键（可在插件页「快捷键」卡片中录制修改/清除/恢复默认）

`Ctrl+Alt+S` 截图 · `Ctrl+Alt+F` 整屏 · `Ctrl+Alt+R` 录屏 · `Ctrl+Alt+L` 滚动长截

## 说明

- 录屏依赖 PATH 或 WinGet Links 中的 `ffmpeg`；音频通过 WASAPI 采集默认播放设备回环与默认麦克风，停止后与视频混流（GIF 不含音频）。
- 滚动长截图仅当前显示器，上限 8000px；固定页眉页脚/动态内容可能提前停止。

MIT
