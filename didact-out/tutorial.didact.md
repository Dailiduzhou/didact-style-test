---
title: Rust 无栈协程：async/await 如何变成状态机
author: Didact Style Demo
date: December 2, 2026
lang: zh-CN
theme: classic
---

`async fn` 写起来像普通函数，跑起来却能在 `.await` 处暂停、让出线程，之后从断点继续，而且不保留任何调用栈。

编译器为此把异步函数改写成一个状态机。下面从一个两次 `.await` 的函数出发，把这份编译产物逐层拆开。

## 从一个 `async fn` 说起

先看目标函数：它顺序等待两个异步调用，再把结果相加。

:::code-wave

```rust focus=all
async fn page() -> u32 {
    let user = fetch_user().await;   // 挂起点 1
    let order = fetch_order().await; // 挂起点 2
    user + order
}
```

### 调用者的视角

调用 `page()` 拿到的**不是 `u32`**，而是一个实现了 `Future` 的匿名协程对象。此时函数体一行都不会执行，只有执行器反复 `poll` 它，代码才会往前推进。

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

`async fn page() -> u32` 大致等价于返回 `impl Future<Output = u32>` 的普通函数，函数体被收进这个匿名类型里。

:::

## 所谓无栈

无栈协程的局部变量不留在线程栈上。只要变量需要跨过 `.await`，编译器就会把它搬进协程结构体，随对象一起存放在堆上或调用者的栈帧里。

:::diagram-wave

:::frame
<!-- 图 01 · 线程栈与协程对象（挂起态，详见 index.html 连续 SVG） -->
:::

挂起时，线程栈上只保留执行器自身的基础帧，没有为协程预留的栈空间。原本留在栈上的局部变量和执行位置，全部存在右侧的协程结构体里。

:::frame
<!-- 图 01 · 线程栈与协程对象（poll 恢复态，详见 index.html 连续 SVG） -->
:::

恢复执行就是一次普通的 `poll()` 调用。`poll` 帧临时压入线程栈，通过 `&mut self` 读取结构体里的 `state` 跳回对应分支；一旦返回 `Pending`，这个栈帧立刻弹出，线程栈回到挂起前的状态。

:::

驱动这个结构体的接口是 `Future` trait，核心方法只有一个 `poll`：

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

### 三个要素

- **`Output`**：执行完成后的返回值类型（如 `u32`）。
- **`poll`**：执行器推进协程的唯一入口。
- **`Pin`**：一旦开始被 `poll`，协程内部可能出现指向自身的引用，此后不能再在内存中移动（后面 `Pin` 一节细看）。

```rust focus=all
pub enum Poll<T> {
    Ready(T),
    Pending,
}
```

### 两种返回结果

`poll` 只返回两种结果：`Ready(v)` 表示执行完成并交出结果；`Pending` 表示尚未就绪。

按约定，返回 `Pending` 前必须把 `cx` 中的 Waker 注册给事件源，等事件就绪后再通知执行器，避免空转轮询。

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

### 驱动侧：`block_on`

这段极简执行器拿到 `Future` 后，在循环里反复 `poll` 直到返回 `Ready`。这里传入了空实现 `noop_waker()`，遇到 `Pending` 会直接 `continue` 忙等；真实执行器则会在此挂起线程，等 Waker 触发再唤醒。

:::

## 编译器生成的状态机

把 `page()` 的每个 `.await` 拆成一个状态，挂起点之间的代码就是状态转移。编译器生成的骨架，本质上是一个 `enum` 配上 `poll` 里的 `match`：

:::code-wave

```rust title="page().didact.rs" focus=1,3:4
enum PageFuture {
    Start,
    WaitUser { user_fut: FetchUser },
    WaitOrder { user: u32, order_fut: FetchOrder },
    Done,
}
```

### 每个 `.await` 对应一个变体

不同变体只保存当前阶段需要的字段：`Start` 为空，`WaitUser` 存子协程 `user_fut`，`WaitOrder` 存跨挂起点存活的 `user` 以及下一个子协程 `order_fut`。

同一时刻只有一个变体活跃，进入 `WaitOrder` 后，`user_fut` 占用的字节可以直接给 `user` 和 `order_fut` 复用（见图 02）。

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

### `poll` 里的状态循环

每次 `poll` 进入当前状态分支，处理完后要么切到下一个变体，要么原地返回 `Pending`。外层包一层 `loop`，这样如果前一个子协程立刻就绪，一次 `poll` 就能连续推进多个状态，不必多折返一轮。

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

`Start` 分支先把 `fetch_user()` 构造出来存入 `WaitUser`，随后 `loop` 立刻落入 `WaitUser` 分支去 `poll` 它。

```rust focus=1,2,3
WaitUser { user_fut } => match Pin::new(user_fut).poll(cx) {
    Poll::Pending => return Poll::Pending, // ← 挂起！
    Poll::Ready(user) => { /* 进入 WaitOrder */ }
},
```

### 挂起点 1

轮询 `user_fut` 得到 `Pending` 时，`user_fut` 保持在 `WaitUser` 变体中，外层 `poll` 直接返回 `Pending`。

此时线程栈上没有残留帧，下一次从哪继续完全由 `enum` 的标签值（`WaitUser`）决定。

```rust focus=1:7
WaitOrder { user, order_fut } => match
    Pin::new(order_fut).poll(cx) {
    Poll::Ready(order) => {
        let res = user + order;
        *this = Done;
        return Poll::Ready(res);
    }
    Poll::Pending => return Poll::Pending,
},
```

### 挂起点 2

第二个 `.await` 逻辑对称。`order_fut` 就绪后，把之前留存的 `user` 与刚拿到的 `order` 相加，状态切为 `Done` 并返回 `Poll::Ready(res)`。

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

把这个状态机放回驱动循环，行为就和前面的 `block_on` 一致了。

:::

## 用最小手写例子看状态推进

去掉子协程字段，只留一个状态枚举，可以更直观地看到两次 `poll` 之间发生了什么（省略 `main` 与测试驱动）：

:::code-wave

```rust focus=1:2,4:6
#[derive(Debug, Clone, Copy)]
enum Phase { Fetching, Parsing, Done }

struct StepFuture {
    phase: Phase,
}
```

### 最小状态结构

字段 `phase` 充当状态标签。编译器实际生成的枚举变体名类似于 `S0`、`S1`，这里用语义化名字方便对照。

```rust focus=all
async fn run() -> u32 {
    phase_advance().await; // 第一次 poll 返回 Pending
    1
}
```

### 对应的 `async fn`

它对应这样一个单次挂起的异步函数：第一次 `poll` 返回 `Pending`，第二次返回结果 `1`。

```rust focus=3:14
impl Future for StepFuture {
    type Output = u32;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context) -> Poll<u32> {
        match self.phase {
            Phase::Fetching => {
                self.phase = Phase::Parsing;
                Poll::Pending // 挂起点
            }
            Phase::Parsing => {
                self.phase = Phase::Done;
                Poll::Ready(1)
            }
            Phase::Done => unreachable!(),
        }
    }
}
```

### 先改状态，再返回 `Pending`

注意 `Fetching` 分支的顺序：必须先把 `phase` 改写为 `Parsing`，再返回 `Pending`，否则下一次 `poll` 还会重新进入 `Fetching`。

```rust focus=all
// 手动连续 poll 两次的结果：
// poll 1 -> Pending,  phase = Parsing
// poll 2 -> Ready(1), phase = Done
```

### 两次 `poll` 的结果

连续驱动两次：第一次返回 `Pending` 且状态变为 `Parsing`；第二次进入 `Parsing` 分支，切到 `Done` 并返回 `Ready(1)`。

:::

## `.await` 的展开与内联体积

单个 `.await` 表达式会被展开为一个 `loop` + `poll` 循环：

:::code-wave

```rust focus=all
let user = fetch_user().await;
```

### 一行 `.await`

代码里只写了这一行。向下滚动看它的等价展开（示意）：

```rust focus=1:6
let user = loop {
    match Pin::new(&mut fut).poll(cx) {
        Poll::Ready(v) => break v,
        Poll::Pending => return Poll::Pending,
    }
};
```

### 展开后的循环

每次进入循环先 `poll` 一次子协程：返回 `Ready(v)` 就 `break` 取出结果往下执行；返回 `Pending` 则直接从外层 `poll` 函数 `return`，把控制权交回执行器，调用栈随之清空。

```rust focus=1[11:29]
let user = fetch_user().await;
```

### 挂起即返回

回到 `fetch_user().await`。挂起只是按普通函数路径直接返回 `Pending`；下次被唤醒时，`poll` 通过状态标签重新跳回这里。

```rust focus=all
// 示意大小（按 enum 联合体布局）：
// ready()   ->  1 B  （无挂起点、无局部状态）
// page()    -> 24 B  （标签 + 最大活跃变体）
// handler() -> 24 B  （按值内联 page()，无额外堆指针）
```

### 对象体积与按值内联

协程对象的大小取决于状态标签加上占用最大的那个变体（含对齐填充）。嵌套调用另一个 `async fn` 时，子协程按值内联进外层 `enum`，不经过堆分配：只要外层 `handler()` 没有新增跨挂起点状态，总大小不会翻倍。

:::

## Waker 唤醒机制

只返回 `Pending` 还不够，执行器必须知道何时再次轮询。`Context` 携带了一个 `Waker`，协程在挂起前把它克隆一份交给底层事件源（定时器、socket 等）：

:::diagram-wave

:::frame
<!-- 图 04 · Waker 唤醒闭环（休眠态，详见 index.html 连续 SVG） -->
:::

返回 `Pending` 之前，协程先将 `cx.waker().clone()` 交给事件源保存。之后执行器可以挂起线程，在收到通知前不再空转轮询。

:::frame
<!-- 图 04 · Waker 唤醒闭环（唤醒态，详见 index.html 连续 SVG） -->
:::

定时器到期或 I/O 就绪后，事件源调用 `waker.wake()`。执行器将原地址上的同一个协程重新放回就绪队列并再次 `poll`，状态机从上次停下的变体继续。

:::

## Pin 与自引用

把跨 `.await` 的局部变量收进同一个结构体，会引出**自引用（self-reference）**问题：结构体的一个字段可能直接存着另一个字段的地址。

:::code-wave

```rust title="self_ref.rs" focus=all
async fn read_buf() {
    let buf = [1u8, 2, 3, 4];
    let ptr = &buf[0];    // 指向自己内部！
    io_wait(ptr).await;   // 一起存进状态机
}
```

### 跨 `.await` 借用形成自引用

一旦第一次 `poll` 执行到 `io_wait(ptr).await`，`buf` 和指向它的 `ptr` 会同时留在协程结构体里，`ptr` 存的就是对象内部的内存地址（如图中 `0x1000`）。

```rust title="move_danger.rs" focus=all
// 假设 fut 在 0x1000 处已被 poll 并挂起：
let moved = fut; // 若按字节 move 到 0x2000
// moved.ptr 仍指向旧地址 0x1000 -> 悬垂
```

### 如果允许 `move`：内部指针悬垂

在已经被 `poll` 过的前提下，如果还允许按字节浅拷贝（`memcpy`）把对象 `move` 到 `0x2000`，编译器不会重写内部指针，`moved.ptr` 仍指着已失效的 `0x1000`，形成悬垂指针。（尚未开始 `poll` 时内部借用还未建立，移动是合法的。）

```rust title="pin_contract.rs" focus=2
fn poll(
    self: Pin<&mut Self>, // 承诺：永不移动
    cx: &mut Context<'_>,
) -> Poll<Self::Output>
```

### `Pin<&mut Self>` 与 `!Unpin`

因此 `Future::poll` 要求接收 `self: Pin<&mut Self>`。编译器生成的异步状态机默认标记为 `!Unpin`，配合 `Pin` 在类型系统层面禁止对象开始 `poll` 后再被安全代码移动。

Waker 决定何时重新调度，`Pin` 保证重新进入时内部地址依然有效。

:::

## 回到最初的 `page()`

:::code-wave

```rust focus=all
async fn page() -> u32 {
    let user = fetch_user().await;
    let order = fetch_order().await;
    user + order
}
```

### 拆解后的全貌

再看开头这几行代码，底层对应的就是前面拆出的四件事：

- 匿名 `enum` 保存各个 `.await` 状态，同一时刻只活跃一个变体；
- 返回 `Pending` 即普通函数返回，线程栈不保留挂起帧；
- `Waker` 负责在事件就绪时重新入队，`Pin` 配合 `!Unpin` 防止自引用悬垂；
- 嵌套 `async` 调用按值内联，不额外分配堆内存。

```rust focus=all
// 对照关系：
// async fn -> 编译器生成的 enum 状态机
// .await   -> poll 子协程；Pending 则直接 return
// Waker    -> 事件就绪后重新调度执行器
// Pin      -> 开始 poll 后固定内存地址
```

### 往真实运行时延伸

看 `tokio::spawn`、`join!`、`select!` 这类运行时组件时，也可以按同一套模型拆解：它们各自负责调度循环，或把多个子状态机组合成一个更大的 `Future`。

:::
