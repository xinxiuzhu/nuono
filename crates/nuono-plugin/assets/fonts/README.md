# 帮助卡与状态卡共享内嵌字体

`NuonoStatusSans.ttf`（常规字重 450）与 `NuonoStatusSansBold.ttf`（粗体字重 700）均从 [Google Fonts 的 Noto Sans SC](https://github.com/google/fonts/tree/main/ofl/notosanssc) 生成。随附 `OFL.txt` 为原许可证；字体保留原版权声明，并将家族名称统一为 Nuono Status Sans，使 `nuono-canvas` 可自动按 `FontWeight::Regular` / `FontWeight::Bold` 切换真实粗细层级。

保留 GB2312 中文、ASCII、Latin-1、常用标点、假名和全角字符，不依赖部署机器的系统字体。

维护时在临时 Python 环境安装 `fonttools`，执行：

```sh
python xtask/scripts/subset_status_font.py NotoSansSC.ttf crates/nuono-plugin/assets/fonts/NuonoStatusSans.ttf 450
python xtask/scripts/subset_status_font.py NotoSansSC.ttf crates/nuono-plugin/assets/fonts/NuonoStatusSansBold.ttf 700
```
