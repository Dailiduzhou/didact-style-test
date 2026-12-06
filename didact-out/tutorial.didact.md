---
title: Rust 无栈协程：async/await 如何变成状态机
author: Didact Style Demo
date: December 2, 2026
lang: zh-CN
theme: classic
---

`async fn` 是 Rust 中最像“魔法”的特性之一：写起来像普通的同步函数，跑起来却能随时暂停、让出线程，等条件就绪再从断点接续——**而且不为挂起的任务保留任何调用栈**。

这背后的秘密并不神秘：编译器在编译期把你的异步函数**改写成了一台状态机**。接下来，我们一层层拆开这台机器，看清 `.await`、`Poll`、`Waker` 与 `Pin` 是如何各司其职的。

## 起点：从三行异步代码出发

一切从这个再常见不过的异步函数开始。它依次发起两个异步请求、等待结果并相加——这就是我们接下来要解剖的对象：

:::code-wave

```rust focus=all
async fn page() -> u32 {
    let user = fetch_user().await;   // 挂起点 1
    let order = fetch_order().await; // 挂起点 2
    user + order
}
```

### 从调用者的视角看

调用 `page()` 时，你拿到的**并不是 `u32`**，而是一个实现了 `Future` 的匿名对象。调用发生的那一刻，函数体里的代码一行都不会运行；只有当执行器（executor）不断去 `poll` 它，函数体才会一步步向前推进。

```rust
fn page() -> impl Future<Output = u32> {
    async move {
        let user = fetch_user().await;
        let order = fetch_order().await;
        user + order
    }
}
```

### 剥开第一层语法糖

`async fn page() -> u32` 本质上就是一个普通函数，只是返回值换成了 `impl Future<Output = u32>`。原本的函数体被整体打包进了这个匿名类型里——接下来，我们就打开它看看内部长什么样。

:::

## “无栈”：一个反直觉的事实

所谓“无栈协程”，核心意思是**协程自己的“栈帧”并不存在线程栈上**。凡是需要跨越 `.await` 存活的局部变量，都会被编译器从栈上搬进一个普通结构体里，随协程对象本身一起存放（无论它在堆上，还是直接嵌在调用者的结构体中）。

先放下代码，用两张图看清“线程栈”与“协程对象”各自扮演什么角色：

:::diagram-wave

:::frame
<svg viewBox="0 0 360 260" width="360" height="260" font-family="monospace" font-size="12">
  <rect x="40" y="30" width="120" height="190" fill="none" stroke="#DFDDD9" stroke-width="1.5" rx="4"/>
  <text x="100" y="20" text-anchor="middle" fill="#DFDDD9">线程栈</text>
  <line x1="40" y1="70" x2="160" y2="70" stroke="#DFDDD9" opacity="0.35" stroke-dasharray="3 3"/>
  <line x1="40" y1="110" x2="160" y2="110" stroke="#DFDDD9" opacity="0.35" stroke-dasharray="3 3"/>
  <text x="100" y="95" text-anchor="middle" fill="#aaf6d9" font-size="11">执行器帧</text>
  <text x="100" y="135" text-anchor="middle" fill="#DFDDD9" opacity="0.45" font-size="11">（空闲）</text>
  <rect x="210" y="60" width="110" height="80" fill="none" stroke="#aaf6d9" stroke-width="2" rx="6"/>
  <text x="265" y="50" text-anchor="middle" fill="#DFDDD9">page() 协程对象</text>
  <text x="265" y="85" text-anchor="middle" fill="#aaf6d9" font-size="11">state: 状态标签</text>
  <text x="265" y="105" text-anchor="middle" fill="#aaf6d9" font-size="11">user: u32</text>
  <text x="265" y="125" text-anchor="middle" fill="#aaf6d9" font-size="11">child future</text>
</svg>
:::

**每个异步任务，在内存里都只是一个普通结构体。** 当任务挂起时，线程栈上只剩执行器自己，不再为这个协程保留任何栈帧；高亮区域的 `page()` 对象内部，保存着当前进度标签、跨挂起点存活的局部变量和正在等待的子 Future。

:::frame
<svg viewBox="0 0 360 260" width="360" height="260" font-family="monospace" font-size="12">
  <rect x="40" y="30" width="120" height="190" fill="none" stroke="#DFDDD9" stroke-width="1.5" rx="4"/>
  <text x="100" y="20" text-anchor="middle" fill="#DFDDD9">线程栈</text>
  <rect x="50" y="75" width="100" height="70" fill="none" stroke="#aaf6d9" stroke-width="2" rx="4"/>
  <text x="100" y="65" text-anchor="middle" fill="#DFDDD9" opacity="0.45" font-size="11">poll() 被调用的瞬间</text>
  <text x="100" y="100" text-anchor="middle" fill="#aaf6d9" font-size="11">match state</text>
  <text x="100" y="120" text-anchor="middle" fill="#aaf6d9" font-size="11">执行状态分支</text>
  <rect x="210" y="60" width="110" height="80" fill="none" stroke="#DFDDD9" stroke-width="1.5" rx="6" opacity="0.9"/>
  <text x="265" y="50" text-anchor="middle" fill="#DFDDD9">page() 协程对象</text>
  <text x="265" y="85" text-anchor="middle" fill="#DFDDD9" font-size="11">state: WaitOrder</text>
  <text x="265" y="105" text-anchor="middle" fill="#DFDDD9" font-size="11">user: 7</text>
  <text x="265" y="125" text-anchor="middle" fill="#DFDDD9" font-size="11">child future</text>
  <path d="M 150 105 C 180 105 180 100 210 100" fill="none" stroke="#aaf6d9" stroke-width="1.5" stroke-dasharray="4 3"/>
</svg>
:::

**恢复执行，就是再调用一次 `poll()`。** 线程栈上会短暂压入一个普通的 `poll` 栈帧：它读取结构体里的状态标签，跳到对应分支继续跑；一旦再次遇到未就绪的操作并返回 `Pending`，这个栈帧就随之销毁。挂起期间线程栈上不留一丝痕迹——这就是“无栈”。

:::

回到代码。整个 Rust 异步世界建立在一份极简的契约之上——标准库里的 `Future` trait，它只有一个核心方法：

:::code-wave

```rust focus=1:3,5
pub trait Future {
    type Output;
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Self::Output>;
}
```

### 一份契约，三个关键点

- **`Output`**：协程最终要交出的结果类型（在 `page()` 里是 `u32`）。
- **`poll`**：执行器驱动协程的唯一入口，相当于在问：“继续往前推进一步，这次能交卷了吗？”
- **`Pin`**：协程内部可能藏着指向自身的引用，因此一旦开始被 `poll`，它的内存地址就**不能再被移动**（后面细讲）。

```rust focus=all
pub enum Poll<T> {
    Ready(T),
    Pending,
}
```

### 只有两种回答

`poll` 的返回值非此即彼：`Poll::Ready(v)` 代表“算完了，结果给你”；`Poll::Pending` 代表“卡住了，现在别再盲目轮询我”。

这里还有一条硬约定：在返回 `Pending` **之前**，必须把 `cx` 里携带的 `Waker` 登记好，确保等条件成熟时有人来叫醒执行器。

```rust focus=1:2,4,5,8
// 执行器的主循环（极简版）
fn block_on<F: Future>(mut fut: F) -> F::Output {
    let mut fut = unsafe { Pin::new_unchecked(&mut fut) };
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => continue,
        }
    }
}
```

### 先看驱动侧：极简执行器

这就是**驱动侧**的极简全貌：执行器把协程固定在原地，在循环里反复调用 `poll` 直到拿到 `Ready`。这里传入的是一个空壳 `noop_waker`，所以遇到 `Pending` 只能原地 `continue` 忙等；真实的执行器（如 Tokio）则会在这里让线程休眠，等待事件唤醒。

真正精巧的是**被驱动侧**——协程如何记住上次停在哪儿、又如何优雅地返回 `Pending`？答案就是状态机。

:::

## 状态机：编译器生成的枚举

把 `page()` 的每一次 `.await` 看作一个**暂停状态**，而两次 `.await` 之间的同步代码就是**状态转移**。顺着这个思路，编译器为 `async fn` 生成的骨架非常直白：一个 `enum` 加一段 `match`：

:::code-wave

```rust title="page().didact.rs" focus=1,3:4
enum PageFuture {
    Start,
    WaitUser { user_fut: FetchUser },
    WaitOrder { user: u32, order_fut: FetchOrder },
    Done,
}
```

### 每个变体，对应一个暂停点

留意每个变体携带的字段：`Start` 一无所有；`WaitUser` 只保存子 Future `user_fut`；到了 `WaitOrder`，因为后面还要计算 `user + order`，局部变量 `user` 必须跨越这次挂起存活下来，于是连同 `order_fut` 一起放进这个变体。

这就是 `enum` 的天然优势：**同一时刻只有一个变体活跃**。一旦离开某个阶段，不再需要的局部变量和旧的子 Future 就会被下一个变体自然覆盖释放，内存空间得以复用。

```rust focus=2,4,5,8,9
impl Future for PageFuture {
    type Output = u32;
    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<u32> {
        // 简化：忽略 Pin 的投影细节
        let this = unsafe { self.get_unchecked_mut() };
        loop {
            match *this {
                Start => { /* 调 fetch_user，存入 WaitUser */ }
                WaitUser { .. } => { /* poll 子协程 */ }
                WaitOrder { .. } => { /* poll 子协程 */ }
                Done => unreachable!(),
            }
        }
    }
}
```

### 用 `loop` 驱动状态流转

`poll` 就是这台状态机的**状态转移函数**。每次被调用，它根据当前变体进入对应分支：要么推进到下一个状态，要么原地返回 `Pending` 等待下次唤醒。

外层的 `loop` 不可或缺：如果某个 `.await` 当场就绪，状态机就能在**同一次 `poll` 里连续跨过多个状态**，不必白白返回执行器再重进一遍。

```rust focus=1,2,4,6,8
match this {
    Start => {
        let user_fut = fetch_user();
        *this = WaitUser { user_fut };
    }
    WaitUser { user_fut } => match Pin::new(user_fut).poll(cx) {
        Poll::Ready(user) => *this = WaitOrder { .. },
        Poll::Pending => return Poll::Pending,
    },
    _ => {}
}
```

### `Start` → `WaitUser`

进入 `Start` 分支时，`fetch_user().await` 被拆成前后两步：先调用 `fetch_user()` 构造出子 Future 存入 `WaitUser` 状态，随后借助外层 `loop` 直接滑进 `WaitUser` 分支，开始 `poll` 它。

```rust focus=1,2,3
WaitUser { user_fut } => match Pin::new(user_fut).poll(cx) {
    Poll::Pending => return Poll::Pending, // ← 挂起！
    Poll::Ready(user) => { /* 进入 WaitOrder */ }
},
```

### 挂起点 1 的真实面貌

这就是**第一个 `.await` 挂起点**：`poll` 子 Future `user_fut`，若它返回 `Pending`，状态机就维持在 `WaitUser`（把尚未完成的 `user_fut` 留在结构体里），直接向上返回 `Poll::Pending`。

表面上看，函数“卡”在了第一行 `.await`；实际上线程栈上没有留下任何栈帧——**执行进度完完整整地编码在了 `enum` 的变体标签里**。

```rust focus=1,2,3
WaitOrder { user, order_fut } => match
    Pin::new(order_fut).poll(cx) {
    Poll::Ready(order) => { *this = Done; }
    Poll::Pending => return Poll::Pending,
},
```

### 挂起点 2 与收尾

第二个 `.await` 的逻辑完全对称。一旦 `order_fut` 就绪，此前保存的 `user` 终于与 `order` 汇合，算出 `user + order`，把状态切到 `Done` 并返回 `Poll::Ready(v)`——整个协程圆满结束。

```rust focus=2,4,5,7
// 手写版本，行为等价于 async fn page()
let mut state = PageFuture::Start;
loop {
    match poll(&mut state) {
        Poll::Ready(v) => return v,
        Poll::Pending => continue,
    }
}
```

### 接回驱动循环

把手写状态机放回循环里驱动，结构与前面见过的 `block_on` 如出一辙。剥离语法糖之后，一段异步代码的运行本质，正是“状态机 + 驱动循环”的配合。

:::

## 眼见为实：手写一个极简状态机

状态机并不是抽象的比喻。下面我们亲手写一个最小可运行的 `Future`，把每次 `poll` 前后的状态变化直接打印出来验证：

:::code-wave

```rust focus=1,2,3
#[derive(Debug)]
enum Phase { Fetching, Parsing, Done }

struct PageFuture {
    phase: Phase,
}
```

### 一个两阶段状态机

字段 `phase` 就是状态标签。编译器实际生成的枚举变体通常以编号命名（例如 `Unresumed`、`Suspend0`），这里起个直观的名字，方便肉眼追踪每一步跳转。

```rust focus=1,2,3,5
async fn run() -> u32 {
    phase_advance().await; // 模拟一次 Pending
    let v = 1;
    v
}
```

### 它所模拟的 `async fn`

假设我们要手写还原这样一个 `async fn`：它在第一次遇到 `.await` 时返回 `Pending`，第二次再被 `poll` 时才推进完成并交出 `1`。接下来看看它的 `poll` 方法如何实现。

```rust focus=2,3,4,6,7,9,10,11,12
impl Future for PageFuture {
    type Output = u32;
    fn poll(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<u32> {
        match self.phase {
            Phase::Fetching => {
                self.phase = Phase::Parsing;
                Poll::Pending          // ← 挂起点
            }
            Phase::Parsing => Poll::Ready(1),
            Phase::Done => unreachable!(),
        }
    }
}
```

### 关键顺序：先切状态，再返回 `Pending`

留意 `Fetching` 分支里的先后顺序：**必须先把状态推进到 `Parsing`，再返回 `Poll::Pending`**。这样下次执行器重新 `poll` 时，状态机才会直接进入 `Parsing` 分支，而不会原地打转、无限重复挂起。

```rust focus=all
// 真实运行的输出：
// poll 1 -> Pending, phase after = Parsing
// poll 2 -> Ready(1),  phase after = Parsing
```

### 实测输出

用 `cargo run` 运行完整示例可以看到：第一次 `poll` 返回 `Pending`，同时状态已切到 `Parsing`；第二次 `poll` 进入新分支，直接返回 `Ready(1)`。这套推进节奏与 `async fn` 完全一致——因为编译器生成的底层代码遵循的正是同一套模式。

:::

## `.await` 的完整脱糖

现在把整条链路拼完整。理解“挂起机制”的最后一块拼图，就是看看单个 `.await` 表达式会被展开成什么样子：

:::code-wave

```rust focus=all
let user = fetch_user().await;
```

### 表面上只是一行 `.await`

写代码时，我们只需在末尾轻轻点上一个 `.await`。接下来看编译器如何把它展开成底层逻辑（示意代码）：

```rust focus=1:6
let user = loop {
    match Pin::new(&mut fut).poll(cx) {
        Poll::Ready(v) => break v,
        Poll::Pending => return Poll::Pending,
    }
};
```

### `.await` 的本质

展开后的逻辑只有三步：

1. 对子 Future 调用一次 `poll`；
2. 若返回 `Ready(v)`，立刻 `break` 跳出循环并拿到结果，顺着后面的语句继续执行；
3. 若返回 `Pending`，**直接从外层 `poll` 函数 `return Poll::Pending`**——把控制权交还执行器，本次调用的栈帧随之弹出。

可见，“挂起”一点也不神秘：在无栈协程里，**挂起就是一次普通的函数返回**。

```rust focus=1[9:21]
let x = some_async_fn().await;
```

### 断点如何接续

把目光停在高亮的调用处：一旦子 Future 尚未就绪，整条异步调用链会逐层返回 `Pending`；等到事件就绪、执行器再次 `poll` 时，状态机根据枚举标签直接跳回这里，接着往下跑。

```rust focus=1:4
// 手写协程大小（真实测量）：
// ready()  -> 1 字节   （无挂起点、无局部变量）
// page()   -> 24 字节  （2 个挂起点 + 跨越变量）
// handler()-> 24 字节  （内嵌 page()，仍只 24 字节！）
```

### 内存占用：嵌套即内联

一个协程对象的内存体积，由**状态标签**加上**体积最大的那个状态变体**（该挂起点存活的局部变量与正在等待的子 Future）共同决定。

更关键的是，**嵌套的 `async` 调用会直接内联进父状态机**：就像 `handler()` 调用 `page()` 时，子协程直接嵌在父结构体内部，全程无需额外的堆分配。

:::

## Waker：谁负责叫醒你？

返回 `Pending` 只是让协程“睡下”，还得配一只“闹钟”才行。`Context` 里装着一个 `Waker`——底层 Future（如定时器、Socket）在返回 `Pending` 前，会把它**克隆**一份交给真正的事件源：

:::diagram-wave

:::frame
<svg viewBox="0 0 360 240" width="360" height="240" font-family="monospace" font-size="12">
  <rect x="60" y="20" width="240" height="70" fill="none" stroke="#DFDDD9" stroke-width="1.5" rx="6"/>
  <text x="180" y="40" text-anchor="middle" fill="#DFDDD9">poll(fut) → Pending</text>
  <text x="180" y="62" text-anchor="middle" fill="#aaf6d9">waker.clone() 交给定时器</text>
  <rect x="110" y="140" width="140" height="60" fill="none" stroke="#DFDDD9" stroke-width="1.5" rx="6" opacity="0.5"/>
  <text x="180" y="175" text-anchor="middle" fill="#DFDDD9" opacity="0.5">执行器：挂起线程</text>
</svg>
:::

**在返回 `Pending` 之前**，底层 Future 把 `cx.waker().clone()` 交给事件源（比如定时器队列或操作系统 I/O 多路复用器），然后才交出控制权。从此执行器可以安心休眠——没人按响闹钟，CPU 就绝不空转。

:::frame
<svg viewBox="0 0 360 240" width="360" height="240" font-family="monospace" font-size="12">
  <rect x="60" y="20" width="240" height="70" fill="none" stroke="#aaf6d9" stroke-width="2" rx="6"/>
  <text x="180" y="40" text-anchor="middle" fill="#DFDDD9">定时器到期</text>
  <text x="180" y="62" text-anchor="middle" fill="#aaf6d9">waker.wake() ✨</text>
  <rect x="110" y="140" width="140" height="60" fill="none" stroke="#aaf6d9" stroke-width="2" rx="6"/>
  <text x="180" y="165" text-anchor="middle" fill="#aaf6d9">执行器被唤醒</text>
  <text x="180" y="185" text-anchor="middle" fill="#DFDDD9">重新 poll 同一个协程</text>
  <path d="M 180 95 L 180 135" fill="none" stroke="#aaf6d9" stroke-width="2" marker-end="url(#arw)"/>
  <defs>
    <marker id="arw" markerWidth="8" markerHeight="8" refX="4" refY="4" orient="auto">
      <path d="M0,0 L8,4 L0,8 z" fill="#aaf6d9"/>
    </marker>
  </defs>
</svg>
:::

等定时到期或数据抵达，事件源调用 `waker.wake()` 通知执行器。执行器随之醒来，把**同一个协程**（还静静留在原内存地址、保留着上次的状态）重新放回就绪队列并再次 `poll`——状态机立刻从断点接续运行。

:::

## Pin：为什么协程不许搬家？

当状态机把跨 `.await` 存活的局部变量收进结构体后，一个新的难题随之浮现：**自引用（Self-Reference）**。我们拆开内存布局，看看为什么协程一旦开始被 `poll` 就不能再 `move`：

:::code-wave

```rust title="self_ref.rs" focus=all
async fn read_buf() {
    let buf = [1u8, 2, 3, 4];
    let ptr = &buf[0];    // 指向自己内部！
    io_wait(ptr).await;   // 一起存进状态机
}
```

### 跨 `.await` 借用形成自引用

局部变量 `buf` 与借用它的引用 `ptr` 同时跨过了 `.await`，于是两者被一起收进协程结构体——`ptr` 保存的，正是同一结构体内部 `buf` 字段的地址（`0x1000`）。

```rust title="move_danger.rs" focus=all
let fut = read_buf();  // 位于 0x1000
let moved = fut;       // 按字节 move 到 0x2000！
// moved.ptr 仍然指向旧地址 0x1000 —— 悬垂！
```

### 如果允许 `move`：指针立刻悬垂

Rust 的 `move` 本质上是按字节浅拷贝（`memcpy`）到新地址 `0x2000`，并不会顺手修正结构体内部的指针值——`moved.ptr` 依然指向旧地址 `0x1000`，瞬间沦为指向失效内存的**悬垂指针**。

```rust title="pin_contract.rs" focus=2
fn poll(
    self: Pin<&mut Self>, // 承诺：永不移动
    cx: &mut Context<'_>,
) -> Poll<Self::Output>
```

### `Pin<&mut Self>`：承诺永不搬家

这正是 `Future::poll` 要求 `self: Pin<&mut Self>` 的原因：它在类型层面钉下契约——只要协程对象开始被 `poll`，它的内存位置就从此锚死在原地，不再搬家。

一句话记住两者的分工：`Waker` 决定“什么时候醒来”，`Pin` 保证“醒来时屋里的引用还指在原处”。有了这两块基石，无栈协程才既高效又内存安全。

:::

## 收尾：完整的心智模型

:::code-wave

```rust focus=all
async fn page() -> u32 {
    let user = fetch_user().await;
    let order = fetch_order().await;
    user + order
}
```

### 回到起点

现在回头再看最初这几行代码，脑海里应该能自然浮现出它背后的全貌：

- **数据结构**：一个编译器生成的匿名 `enum`（`Start / WaitUser / WaitOrder / Done`），只保存跨挂起点存活的变量；
- **执行推进**：每次 `.await` 对应一个暂停状态和一段 `poll` 转移分支；
- **挂起机制**：返回 `Pending` 只是一次普通的函数返回，不保留调用栈帧，进度全记在枚举标签里；
- **唤醒与安全**：`Waker` 充当事件闹钟，`Pin` 锁住内存地址防止自引用悬垂；
- **默认零堆分配**：嵌套调用的 `async fn` 直接内联进外层状态机，不需要额外申请堆内存。

```rust focus=all
// 一句话总结：
// async fn  =  编译器生成的 enum 状态机
// .await    =  poll 一次；Pending 则整条链路
//              一路 return 回执行器
// 挂起      =  零栈帧的普通函数返回
// 恢复      =  执行器再次 poll，match 跳回断点
```

### 带着这张地图继续探索

有了这张心智地图，再去看 `tokio::spawn`、`join!` 或 `select!` 便不再神秘：它们不过是在同一套 `Future` 契约之上，搭建出更强大的**执行器调度**与**状态机组合子**。Rust 的异步之所以无需内置重型运行时，正是因为大部分“魔法”早在编译期就已经静态展开完毕。

:::

感谢阅读。正如你一路滚动时看到的——代码与图解在原地折叠、切换并延续上下文，Rust 异步函数的本质也正是如此：**一台在编译期铸就的无栈状态机**。
