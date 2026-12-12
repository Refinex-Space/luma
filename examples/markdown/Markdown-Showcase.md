---
title: 海湾观测手记
author: Luma
date: 2026-12-12
language: zh-CN
---

# 海湾观测手记

清晨六点，记录员打开东岸测站的日志。**今天的第一件事**是核对夜间的潮位曲线。下面的数据均为示例，适合在 **Write** 里修改，再切换到 **Source** 和 **Preview** 检查原文与排版。

![海湾观测站的两次涨潮和两次退潮](./assert/tide.svg "24 小时潮位曲线")

[观测清单](#观测清单) · [表格](#表格) · [公式](#公式) · [代码](#代码) · [图表](#图表) · [文档末尾](#文档末尾)

## 观测清单

- [x] 校准东岸水尺
- [ ] 检查浮标的电池容量
  - [x] 记录上次充电时间
  - [ ] 更换备用电池
- [ ] 在记录中补上水温、风向、气压和能见度。把窗口收窄后，检查这条长任务换行时，第二行是否仍与正文左侧对齐。
- [X] 汇总当天的原始文件

## 表格

### 基础数据

| 时间 | 测站 | 潮高（m） | 备注 |
| :--- | :---: | ---: | :--- |
| 00:00 | 东岸 | 1.10 | 低水位，等待下一轮观测 |
| 06:00 | 东岸 | 3.00 | **第一次高潮** |
| 12:00 | 南堤 | 0.70 | 全天最低点，数据已复核 |
| 18:00 | 西港 | 2.60 | 第二次高潮，风速略有上升 |

### 长短列和特殊内容

| 编号 | 描述 |
| --- | --- |
| A | 短句。 |
| B | 连续的中文段落可以用来检验列宽分配。当窗口逐渐变窄，长列应自动折行，同时为旁边的短编号保留足够空间。 |
| C | 转义管道符 a \| b、行内代码 `a\|b`、[跳转到公式](#公式) 和 *强调文字*。 |
| D | 第一行<br>第二行<br>第三行 |
| E | |
| F | `station_east_2026_12_12_06_00_00_observation_record.json` |

### 无外侧分隔符

名称 | 英文名 | 单位
:--- | :---: | ---:
潮高 | Height | m
水温 | Temperature | °C

### 宽表

| 测站 | 00 时 | 02 时 | 04 时 | 06 时 | 08 时 | 10 时 | 12 时 | 14 时 | 16 时 | 18 时 | 20 时 | 22 时 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 东岸 | 1.1 | 1.5 | 2.6 | 3.0 | 2.5 | 1.2 | 0.7 | 1.3 | 2.2 | 2.6 | 2.0 | 1.4 |
| 南堤 | 1.2 | 1.6 | 2.7 | 3.1 | 2.4 | 1.3 | 0.8 | 1.4 | 2.1 | 2.7 | 2.2 | 1.3 |

## 公式

### 行内公式

令 $h(t)$ 表示时刻 $t$ 的潮高。两个观测值的平均数是 $\frac{a+b}{2}$。行内代码 `$x^2$` 和转义的美元符号 \$25 应保留原意。

### 单行与多行块公式

$$E=mc^2$$

$$
\bar{h}=\frac{1}{n}\sum_{i=1}^{n}h_i
$$

$$
f(x)=\begin{cases}
x^2 & x\geq 0 \\
-x & x<0
\end{cases}
$$

### 矩阵、积分与对齐

$$
A=\begin{bmatrix}1&2&3\\4&5&6\\7&8&9\end{bmatrix}
$$

$$
\int_{0}^{\infty}e^{-x^2}\,dx=\frac{\sqrt{\pi}}{2}
$$

$$
\begin{aligned}
(a+b)^2 &= (a+b)(a+b) \\
        &= a^2+2ab+b^2
\end{aligned}
$$

### 数学围栏

```math
x=\frac{-b\pm\sqrt{b^2-4ac}}{2a}
```

```latex
\lim_{n\to\infty}\left(1+\frac{1}{n}\right)^n=e
```

## 代码

### Rust

```rust
fn mean(samples: &[f64]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    Some(samples.iter().sum::<f64>() / samples.len() as f64)
}
```

### JavaScript

```javascript
const samples = [1.1, 3.0, 0.7, 2.6];
const highTide = Math.max(...samples);
console.log({ highTide });
```

### Python

```python
from statistics import mean

samples = [1.1, 3.0, 0.7, 2.6]
print(f"平均潮高 {mean(samples):.2f} m")
```

### JSON 与长行

```json
{
  "station": "东岸",
  "heights": [1.10, 3.00, 0.70, 2.60],
  "note": "This deliberately long line tests horizontal scrolling, soft wrapping, and whether the copy button preserves the exact text when a line wraps across the visible edge of the code card."
}
```

### SQL 与波浪号围栏

~~~sql
SELECT station, MAX(height) AS high_tide
FROM observations
GROUP BY station;
~~~

### 未指定语言

```
2026-12-12 06:00  East Pier   3.00 m
2026-12-12 12:00  South Pier  0.70 m
```

### 空代码块

```rust
```

### 嵌套围栏与缩进代码

````markdown
# 这个标题只在示例中出现
```text
- [ ] 这里应显示字面量
```
````

下面使用四个空格缩进。

    tide = 3.0
    print(tide)

## 图表

### 流程图

```mermaid
flowchart LR
    A[采集] --> B{数据完整}
    B -->|是| C[入库]
    B -->|否| D[重新采集]
    D --> A
    C --> E[生成报告]
```

### 时序图

```mermaid
sequenceDiagram
    participant S as 传感器
    participant G as 网关
    participant R as 记录器
    S->>G: 发送读数
    G->>R: 写入时间和潮高
    R-->>G: 已保存
    G-->>S: 确认
```

### 状态图

```mermaid
stateDiagram-v2
    [*] --> Waiting
    Waiting --> Recording
    Recording --> Checking
    Checking --> Recording: Retry
    Checking --> Complete: OK
    Complete --> [*]
```

### 类图

```mermaid
classDiagram
    Station "1" --> "*" Observation
    class Station {
        +String name
        +sample()
    }
    class Observation {
        +float height
        +String time
    }
```

## 正文排版

这里有 **双星号粗体**、__双下划线粗体__、*斜体*、_另一种斜体_、***粗斜体***、~~删除线~~、==重点标记==、<u>下划线</u> 和 `inline code`。

水的分子式为 H~2~O，面积单位为 m^2^。**粗体中的 *强调* 和 `代码`** 可以一起出现。双反引号包住内部反引号，例如 ``foo`bar``。

中文和 English 混排，数字 123.45、全角标点「潮汐」、emoji 🌊、组合字符 café 和日本語の観測記録。

同一段落的第一行
与第二行使用软换行。\
这一行前面有一个显式硬换行。<br>这里使用 HTML 换行。

特殊字符转义：\*星号\*、\_下划线\_、\[方括号\]、\# 井号、\> 引用、\| 竖线、\\ 反斜杠。

HTML 实体：A &amp; B、&lt;sample&gt;、&copy;、&#x1F30A;。

---

## 标题层级

### 三级标题

#### 四级标题

##### 五级标题

###### 六级标题

另一种一级标题
==============

另一种二级标题
--------------

### 同名观测点

第一处同名标题，位于北岸。

### 同名观测点

第二处同名标题，位于南岸。使用目录逐个跳转。

## 列表

- 浮标
  - 温度传感器
  - 电源模块
    - 电池
    - 太阳能板
- 潮位尺

1. 读取本地文件。
2. 核对时间戳。
   1. 检查时区。
   2. 处理重复数据。
3. 生成观测报告。

7. 从指定序号开始。
8. 第二项包含多个段落。

   这一段仍属于第八项。

   > 这一条引用也在列表中。

## 引用与提示

> 潮水从石阶上退下，露出昨夜画的刻度。
>
> > 内层引用保留自己的边线。
>
> 回到外层引用。

> [!NOTE]
> 观测值使用本地时间。第二行记录仪器型号。

> [!TIP]
> 使用右侧目录定位同名标题。

> [!IMPORTANT]
> 原始读数和校正值应分列记录。

> [!WARNING]
> 个别记录缺少时间戳。

> [!CAUTION]
> 这一组数据仅供排版测试。

## 链接、图片与脚注

[返回观测清单](#观测清单) · [带标题的链接](https://example.com/ "示例站点") · [引用式链接][station] · <https://example.org/> · <hello@example.org>

[station]: https://example.org/station "东岸测站"

[![点击图片跳到表格](./assert/tide.svg)](#表格)

当天有两条校准记录[^calibration]。同一脚注可以再次引用[^calibration]，另一条记录使用中文脚注[^备注]。

[^calibration]: 第一条校准记录来自东岸水尺。

[^备注]: 水尺零点与示例数据均为虚构。

## 嵌入 HTML

<table>
  <thead><tr><th>设备</th><th>状态</th><th>位置</th></tr></thead>
  <tbody>
    <tr><td>传感器</td><td>在线</td><td>东岸</td></tr>
    <tr><td>记录器</td><td colspan="2">数据同步中</td></tr>
    <tr><td>备用电源</td><td>就绪</td><td>南堤</td></tr>
  </tbody>
</table>

<p align="center"><strong>居中图注</strong> · 东岸海湾</p>

<!-- 预览里这条注释应该隐藏。 -->

## 边界检查

这几种写法用于检查回退行为，部分编辑器会将其保留为原文。

[[站点索引]] · #观测日志 · :ocean:

测站
: 记录观测数据的地点。

```unknown-language
# 未知语言中的井号不会生成目录项
x = "原样显示"
```

***

## 文档末尾

**最后一行 · 潮位记录已核对。** 滚动到底时，整行应完整显示在状态栏上方。
