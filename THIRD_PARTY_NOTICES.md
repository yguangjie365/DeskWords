# 第三方数据与许可

DeskWords 内置以下公开数据。分发时必须保留本文件，并在应用内保留来源说明。

## ECDICT

- 用途：考试词表、中英释义、音标、词根词缀
- 来源：https://github.com/skywind3000/ECDICT
- 许可：MIT License
- 版权：Copyright (c) 2025 Linwei

```
MIT License

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Tatoeba

- 用途：中英对照例句
- 来源：https://tatoeba.org/
- 许可：CC BY 2.0 FR（部分句子为 CC0）
- 要求：署名。应用内需显示“例句来自 Tatoeba（CC BY 2.0 FR）”。

## 有道词典真人发音（v3 新增，见 ADR-003）

- 用途：美式 / 英式真人单词发音音频，按需下载并缓存于本机 `data/audio/{us|uk}/`
- 来源：https://dict.youdao.com/dictvoice （有道词典公开发音接口，免密钥）
- 版权与署名：发音音频权利归网易有道词典及原权利人所有；DeskWords 仅作个人学习用途的按需缓存与播放，不随应用分发音频文件。分发本应用时须保留本署名。
- 降级：接口不可用、超时或校验失败时静默回退 Windows SAPI。

## Windows 语音合成

- 用途：单词发音兜底
- 来源：Windows SAPI（系统组件），随系统提供，不随本应用分发。
