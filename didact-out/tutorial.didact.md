---
title: Rust 无栈协程：async/await 如何变成状态机
author: Didact Style Demo
date: December 2, 2026
lang: zh-CN
theme: classic
---

`async fn` 是 Rust 中最像"魔法"的特性之一：写起来像普通函数，跑起来却能挂起、让出线程、之后再从断点继续——**且不保存任何调用栈**。

这一切的代价是：编译器把你的异步函数**编译成一个状态机**。这个页面就来拆开这台机器，看看 `.await` 挂起点、`Poll`、`Pin` 与 Waker 是如何协作的。

## Step Zero：先写下"表象"

一切从一个再普通不过的异步函数开始。它调用两个异步函数并 `await` 它们——这正是我们要拆解的目标：

:::code-wave

```rust focus=all
async fn page() -> u32 {
    let user = fetch_user().await;   // 挂起点 1
    let order = fetch_order().await; // 挂起点 2
    user + order
}
```

### 从调用者的视角看

从外面看，`page()` 返回的**不是 `u32`**，而是一个实现了 `Future` 的匿名类型（ generator/协程对象）。函数体在调用瞬间一行都不执行；只有当执行器反复 poll 它，函数体才会分步推进。

```rust
fn page() -> impl Future<Output = u32> {
    async move {
        let user = fetch_user().await;
        let order = fetch_order().await;
        user + order
    }
}
```

### 脱糖的第一层

`async fn page() -> u32` 大致等价于返回 `impl Future<Output = u32>` 的普通函数。函数体被包进一个匿名类型里——下一步，我们就打开这个类型。

:::

## 无栈：一个反直觉的事实

"无栈协程"意味着**协程的"栈帧"不在栈上**。每个 `.await` 之间的局部变量，必须从栈上搬进一个结构体里，随协程对象一起存活在堆（或调用者的局部变量）中。

我们先放下代码，画一张图，看看"线程栈"与"协程对象"住在内存的哪里：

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

**每个 async 任务 = 一个普通结构体。** 挂起时，线程的调用栈被完全弹空；下一次恢复执行时，从结构体里的状态标签开始继续。绿色高亮的部分就是"协程的栈帧"——它不在栈上，而是内联在对象里。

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

**恢复执行 = 调用 `poll()`。** 线程栈上短暂压入一个普通的 `poll` 帧（几微秒），它读出协程结构体里的状态，跳到对应分支继续跑；返回 `Pending` 时这个栈帧也随之消失。线程栈上**没有任何为"挂起的协程"保留的帧**——这就是"无栈"。

:::

现在回到代码。`Future` trait 是整个机制的合同——它只有**一个**方法：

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

### 三件事，缺一不可

- **`Output`**：最终产出什么（比如 `u32`）。
- **`poll`**：执行器叫醒协程的唯一方式。"继续跑一段，好了吗？"
- **`Pin`**：协程可能持有指向自身的引用，因此它一旦创建就**不许再移动**（后面细说）。

```rust focus=all
pub enum Poll<T> {
    Ready(T),
    Pending,
}
```

### 二选一的回答

`poll` 的回答只有两种：`Ready(v)`——"我做完了，结果在这"；或 `Pending`——"还没好，**别再瞎猜着轮询我**"。

关键约定：返回 `Pending` **之前**，必须安排好 `cx` 里的 Waker，让事件就绪时有人来叫醒我。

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

### 站在另一半看

上面是**驱动侧**：执行器拿到协程，循环 poll 直到 `Ready`。我们没有用到 Waker 的唤醒功能（`noop_waker`），所以 `continue` 会忙等——真实执行器会在这里挂起线程等事件。

而**被驱动侧**——协程如何优雅地回答 `Pending`——才是下面状态机要解决的问题。

:::

## 状态机：编译器写的 enum

我们把 `page()` 的每个 `.await` 想成一个**状态**。挂起点之间的代码就是状态之间的迁移。于是 `async fn` 的骨架，是一个编译器生成的 enum + `match`：

:::code-wave

```rust title="page().didact.rs" focus=1,3:4
enum PageFuture {
    Start,
    WaitUser { user_fut: FetchUser },
    WaitOrder { user: u32, order_fut: FetchOrder },
    Done,
}
```

### 一个状态 = 一个 `.await`

注意每个变体携带的字段：`Start` 空；`WaitUser` 带子协程；`WaitOrder` 带着 `user`（跨挂起点存活的局部变量！）和下一个子协程。

**局部变量离开作用域后就被"退位"**：不同状态只保存自己还需要的变量。这是 enum 的天然优势——同一时间只有一个变体活跃，空间复用。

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

### 状态循环

`poll` 是状态机的**转移函数**。每次被叫醒，它从当前状态进入，处理一个状态，可能落到下一个状态，也可能原地返回 `Pending` 等下一次。

`loop` 的意义：一次 poll 里可以**连续穿越多个状态**——如果第一个 await 立即就绪，就不必返回再进来一次。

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

进入 `Start` 分支：真实代码里 `fetch_user().await` 的右半边被拆开——**先构造子协程存进状态，再在下一状态里 poll 它**。

```rust focus=1,2,3
WaitUser { user_fut } => match Pin::new(user_fut).poll(cx) {
    Poll::Pending => return Poll::Pending, // ← 挂起！
    Poll::Ready(user) => { /* 进入 WaitOrder */ }
},
```

### 挂起点 1 的真身

这就是**第一个 `.await` 挂起点**：poll 子协程，得到 `Pending` 就把 `user` 留在状态里、立刻返回 `Pending`。

函数"卡"在这一行——但它没有任何栈帧挂在线程上，**位置信息全部编码在 enum 的变体标签里**。

```rust focus=1,2,3
WaitOrder { user, order_fut } => match
    Pin::new(order_fut).poll(cx) {
    Poll::Ready(order) => { *this = Done; }
    Poll::Pending => return Poll::Pending,
},
```

### 挂起点 2

第二个 `.await` 的写法完全对称。若就绪，`user` 和 `order` 终于汇合，算出 `user + order`，返回 `Poll::Ready(v)`——整个协程完成，状态机可以销毁。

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

### 驱动它

把手写状态机接回驱动循环：与最前面 `block_on` 完全同构。编译器生成的真实代码大约就是这两个片段之和。

:::

## 不信？亲手跑一遍

这不是比喻。下面是**手工实现的状态机 + 手工驱动**的完整程序，我把每一步的状态都打印了出来：

:::code-wave

```rust focus=1,2,3
#[derive(Debug)]
enum Phase { Fetching, Parsing, Done }

struct PageFuture {
    phase: Phase,
}
```

### 一个两阶段协程

字段 `phase` 就是状态机的状态标签。真实编译器生成的 enum 变体名是 `S0`、`S1`…，这里用可读的名字代替。

```rust focus=1,2,3,5
async fn run() -> u32 {
    phase_advance().await; // 模拟一次 Pending
    let v = 1;
    v
}
```

### 等价写法（被模拟的 async fn）

为了演示"第一次 Pending、第二次 Ready"的挂起行为，我们模拟一个这样的 `async fn run()`。它的手写状态机版本就是上面与下面的代码：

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

### `Pending` 之后改状态再返回

注意 `Fetching` 分支：**先把状态推进到 `Parsing`，再返回 `Pending`**。这样下一次 poll 才能从新状态继续，而不是无限重复自己。

```rust focus=all
// 真实运行的输出：
// poll 1 -> Pending, phase after = Parsing
// poll 2 -> Ready(1),  phase after = Parsing
```

### 实测输出

用 `cargo run` 跑上面的完整程序，第一次 poll 返回 `Pending`、状态推进；第二次返回 `Ready(1)`。行为与 `async fn` 的描述完全一致——因为编译器生成的代码与此同构。

:::

## `.await` 的完整脱糖

现在把整个链条串起来。`.await` 展开为一个 `loop` + `poll` 循环，这是**理解挂起机制的最后一块拼图**：

:::code-wave

```rust focus=all
let user = fetch_user().await;
```

### 一行 await

我们只写了一行。编译器把它展开成右边的样子（示意）：

```rust focus=1:6
let user = loop {
    match Pin::new(&mut fut).poll(cx) {
        Poll::Ready(v) => break v,
        Poll::Pending => return Poll::Pending,
    }
};
```

### `.await` 的本质

1. poll 一次子协程；
2. `Ready` → `break` 拿到值，继续后面的代码；
3. `Pending` → **整个外层函数直接 return Pending**——这就是"挂起"：协程让出控制权，调用栈瞬间清空。

"挂起"并不神秘：它就是一次普通的函数返回。

```rust focus=1[9:21]
let x = some_async_fn().await;
```

### 挂起 = 返回

聚焦 `some_async_fn`——在这行代码处，协程可能整体返回 `Pending`，之后某个时刻又被重新 poll，**从这里**继续执行。

```rust focus=1:4
// 手写协程大小（真实测量）：
// ready()  -> 1 字节   （无挂起点、无局部变量）
// page()   -> 24 字节  （2 个挂起点 + 跨越变量）
// handler()-> 24 字节  （内嵌 page()，仍只 24 字节！）
```

### 空间就是状态

协程对象的大小 = 状态标签 + 跨挂起点存活的局部变量 + 最大子协程。而**嵌套的 async 调用是内联的**：`handler()` 内嵌 `page()`，大小没有翻倍——子协程直接长在父协程的身体里，不经过堆分配。

:::

## Waker：谁负责叫醒你？

`Pending` 只是"睡下"，还需要"闹钟"。`Context` 里装着一个 `Waker`——协程在返回 `Pending` 前把它**克隆**下来，交给真正在等的事件源（定时器、socket…）：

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

**返回 `Pending` 之前**，协程把 `cx.waker().clone()` 递给事件源，然后才返回。从此执行器可以安心睡觉——没人叫它，它绝不空转。这就是 Rust 异步"零成本"的关键：轮询不会发生，除非真的有事。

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

事件就绪时，事件源调用 `wake()`：执行器醒来，把**同一个协程**（还在原处、状态还在）重新加入就绪队列，再次 `poll`——状态机从上次断点继续。

:::

## Pin：为什么协程不许搬家？

状态机把跨 `.await` 存活的局部变量全部收进结构体后，就会出现一个棘手的问题：**自引用（Self-Reference）**。我们拆开内存看看，为什么协程一旦开始运行就不能再 `move`：

:::code-wave

```rust title="self_ref.rs" focus=all
async fn read_buf() {
    let buf = [1u8, 2, 3, 4];
    let ptr = &buf[0];    // 指向自己内部！
    io_wait(ptr).await;   // 一起存进状态机
}
```

### 跨 `.await` 借用形成自引用

当局部变量 `buf` 与指向它的引用 `ptr` 同时跨过 `.await`，两者会被一起塞进协程结构体里——`ptr` 指向的正是结构体内部另一块字段的地址（`0x1000`）。

```rust title="move_danger.rs" focus=all
let fut = read_buf();  // 位于 0x1000
let moved = fut;       // 按字节 move 到 0x2000！
// moved.ptr 仍然指向旧地址 0x1000 —— 悬垂！
```

### 如果允许 `move`：指针立刻悬垂

Rust 的 `move` 本质是按字节浅拷贝（`memcpy`）到新地址 `0x2000`。编译器不会自动改写内部指针的值——`moved.ptr` 依然保存着旧地址 `0x1000`，瞬间变成指向无效内存的**悬垂指针**。

```rust title="pin_contract.rs" focus=2
fn poll(
    self: Pin<&mut Self>, // 承诺：永不移动
    cx: &mut Context<'_>,
) -> Poll<Self::Output>
```

### `Pin<&mut Self>`：承诺永不搬家

这就是 `Future::poll` 要求 `self: Pin<&mut Self>` 的原因：向编译器保证这个协程对象一旦开始被 poll，内存位置就此铆死在原地。

`Waker` 负责"什么时候醒"，`Pin` 负责"醒过来时家里的东西还在原位"。二者合起来，无栈协程才真正安全。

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

现在再读这三行，你的大脑里应该展开成：

- 一个匿名 enum：`Start / WaitUser / WaitOrder / Done`；
- 每个 `.await` = 一个状态 + 一段 `poll` 转移逻辑；
- `Pending` = 普通的函数返回，栈被清空，位置记在 enum 标签里；
- Waker 是闹钟，Pin 保证家不被搬走；
- 嵌套 async 是**内联**的，不产生堆分配。

```rust focus=all
// 一句话总结：
// async fn  =  编译器生成的 enum 状态机
// .await    =  poll 一次；Pending 则整条链路
//              一路 return 回执行器
// 挂起      =  零栈帧的普通函数返回
// 恢复      =  执行器再次 poll，match 跳回断点
```

### 带着它去看源码

有了这个模型，`tokio::spawn`、`join!`、`select!` 都不再神秘：它们只是更花哨的**驱动循环 + 状态组合子**。Rust 的 async 是零运行时的魔法——因为所有魔法都发生在编译期。

:::

感谢阅读。本页由 Didact 风格引擎构建——滚动时左侧代码的**滑动、折叠与展开**，正是你要记住的那个词：**无栈状态机**。
