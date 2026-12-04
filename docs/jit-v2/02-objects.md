# 02 对象模型

## 现状

- 对象是 `Gc<VTableObject { vtable, GcRefCell<Object<T>> }>`。
- 属性放在 `PropertyMap { indexed_properties, shape, storage: Vec }`。
- shape 有两种：共享 shape（转换树里的）和唯一 shape（字典模式）。shape 不归 GC 管理。
- 类别数据靠 `NativeObject` 加 `downcast_ref`。每次访问都要经过 `GcRefCell` 的借用标志。

## 对象头

```rust
#[repr(C)]
pub struct ObjectHeader {
    shape: Member<Shape>,        // the cell's header word (01-heap.md)
    slots: Member<SlotArray>,    // out-of-object named properties; the empty singleton when none
    elements: Member<Elements>,  // indexed properties; the empty singleton when none
    hash: Cell<u32>,             // identity hash, 0 = not yet assigned
    flags: Cell<ObjectFlags>,    // u32 bitflags; fits beside `hash` in one word
}
```

对象在内存里依次是：对象头（4 个字），然后是类别固定字段（由 `InstanceType` 决定），最后是对象内槽位 `[Cell<RawValue>; N]`。`N` 和槽位的起始偏移都记在 shape 里。

每种对象一个 `#[repr(C)]` 结构，第一个字段是 `ObjectHeader`：

```rust
#[repr(C)] pub struct ArrayObject      { header: ObjectHeader, length: Cell<u32> }
#[repr(C)] pub struct FunctionObject   { header: ObjectHeader, /* 03-frames.md */ }
#[repr(C)] pub struct TypedArrayObject { header: ObjectHeader, buffer: Member<ArrayBufferObject>,
                                          byte_offset: Cell<usize>, length: Cell<TypedLength>, kind: TypedKind }
#[repr(C)] pub struct ArrayBufferObject { header: ObjectHeader, data: Cell<*mut u8>, byte_length: Cell<usize>,
                                          max_byte_length: Cell<Option<usize>>, detached: Cell<bool> }
```

这些偏移在 `boa_jit_abi` 里用常量写出来，并用 const 断言核对。JIT 按常量偏移读写，不再“看真实对象”去找。

### `InstanceType`

`InstanceType` 是一个 `#[repr(u8)] enum`，存放在 shape 里：

| 分组 | 成员 |
|---|---|
| 普通对象与数组 | `Ordinary`、`Array`、`Arguments(Mapped / Unmapped)` |
| 函数 | `Function`、`BoundFunction`、`Builtin` |
| 包装对象 | `StringWrapper`、`NumberWrapper`、`BooleanWrapper`、`SymbolWrapper`、`BigIntWrapper` |
| 常用内建 | `Error`、`Date`、`RegExp`、`Map`、`Set`、`WeakMap`、`WeakSet`、`Promise`、`Proxy` |
| 二进制数据 | `ArrayBuffer`、`SharedArrayBuffer`、`DataView`、`TypedArray(TypedKind)` |
| 生成器 | `Generator`、`AsyncGenerator` |
| 迭代器 | `ArrayIterator`、`MapIterator`、`SetIterator`、`StringIterator`、`ForInIterator` |
| 特殊 | `ModuleNamespace`、`Global` |
| 其余 | `Host(HostClassId)`、`Boxed(BoxedKind)` |

- `Boxed` 是过渡用的：不常用的内建（Intl、Temporal、`WeakRef`、`FinalizationRegistry`……）暂时继续把数据放在一个堆外 `Box` 里，以后按需要改成固定布局。
- 内部方法用 `match instance_type` 分发：

```rust
pub(crate) fn get(context: &mut Context, scope: &Scope<'_>, object: Local<'_, Object>,
                  key: PropertyKey, receiver: Local<'_, Value>) -> JsResult<Local<'_, Value>> {
    match object.instance_type(context.no_gc()) {
        InstanceType::Proxy => proxy::get(context, scope, object, key, receiver),
        InstanceType::ModuleNamespace => namespace::get(context, scope, object, key),
        InstanceType::Host(class) => host::get(context, scope, class, object, key, receiver),
        InstanceType::TypedArray(_) if key.is_canonical_numeric() => typed::get(context, scope, object, key),
        _ => ordinary::get(context, scope, object, key, receiver),
    }
}
```

- 热路径另有不触发 GC 的快路径，例如 `ordinary::get_own_data(no_gc, object, key) -> Option<Value<'g>>`。它只处理普通的数据属性；遇到 getter、代理或宿主对象时返回 `None`，调用方转去走上面的完整路径。

## Shape

```rust
#[repr(C)]
pub struct Shape {
    header: CellHeader,
    instance_type: InstanceType,
    elements_kind: ElementsKind,
    flags: Cell<ShapeFlags>,
    instance_words: Cell<u16>,           // object size in words, header and class fields included
    inobject_start: u16,                 // word offset of the first in-object slot
    inobject_capacity: Cell<u16>,        // shrinks once when slack tracking completes
    property_count: u32,                 // how many leading descriptors this shape owns
    prototype: Member<Object>,           // null for none
    parent: Member<Shape>,               // back edge in the transition tree; null at a root
    descriptors: Member<DescriptorArray>,
    transitions: Member<Transitions>,    // weak
    proto_info: Member<ProtoInfo>,       // only when PROTOTYPE_SHAPE
    dependents: Member<DependentCode>,   // weak list of T2 code relying on this shape
    construction_counter: Cell<u8>,      // slack tracking, only on initial shapes
    id: u32,                             // stable id for caches keyed across moves and for diagnostics
}
```

### `ShapeFlags`

| 标志 | 含义 |
|---|---|
| `DICTIONARY` | 属性存在 `slots` 的哈希表里，shape 唯一（只属于这一个对象） |
| `PROTOTYPE_SHAPE` | 这个对象被用作原型；shape 唯一，并带有 `ProtoInfo` |
| `NOT_EXTENSIBLE`、`SEALED`、`FROZEN` | 可扩展性与完整性级别，都记在 shape 上，不在对象上 |
| `WATCHED` | 这个对象上有 protector 在看守，任何修改都走慢路径（下文） |
| `DEPRECATED` | 字段的类型被泛化之后，持有旧 shape 的对象在下一次访问时迁移到新 shape |
| `STABLE` | 还没从这个 shape 转换出去过；T2 可以依赖“shape 不变” |

### 描述符

```rust
pub struct PropertyDetails {
    pub location: SlotLocation,      // InObject(u16) | OutOfObject(u32)
    pub attributes: Attributes,      // writable / enumerable / configurable
    pub kind: PropertyKind,          // Data | Accessor
    pub repr: FieldRepr,             // None < Int32 < Number < Any;  Object(HeapKind) < Any
    pub constness: Constness,        // Const | Mutable
}
```

- **`DescriptorArray`** 按前缀共享。shape B 由 A 加一个键得到时：如果 A 的描述符数组正好有 A 的 `property_count` 项（也就是 A 是数组尾部的所有者），就把新项追加到同一个数组里，B 成为新的所有者；否则复制一份。每个 shape 只读前 `property_count` 项，所以共享不会互相干扰。
- **查找**：≤ 8 项时线性扫描；更多时，在描述符数组上懒建一个哈希索引，只认下标小于 `property_count` 的命中。
- **键**是 `PropertyKey`：`Atom`（内化字符串）、`Symbol` 或 `Index(u32)`。描述符表里只放 `Atom` 和 `Symbol`，比较时按指针比较。
- **`FieldRepr` 只是类型保证，不改变存储格式**。槽里存的永远是普通的 `RawValue`，因为 NaN-boxing 下 int32 和 f64 都是直接存的。所以泛化（`Int32` 到 `Number` 再到 `Any`）时，**不需要迁移任何对象**：
  1. 原地改共享描述符里的那一项；
  2. 让依赖这个字段类型的 T2 代码失效；
  3. 给旧 shape 打上 `DEPRECATED`（只在 shape 本身要换的时候）。
- **`Constness`**：一个字段在初始化写之后再被写一次，就从 `Const` 变成 `Mutable`，同时让依赖它的代码失效。T2 可以对已知对象（原型上的方法、模块级对象）的 `Const` 字段做常量折叠。

### 转换

`transitions` 弱引用子 shape。它可能是三种情况之一：

- 没有子 shape；
- 只有一个子 shape：`(key, attributes, kind) → Shape`；
- 一张表。

除了加属性，下面这些也是转换：

- 改 elements kind
- `preventExtensions`、`seal`、`freeze`
- 改原型（`Object.setPrototypeOf` 会得到另一棵树的根）

任何改变都换到另一个 shape，所以**共享 shape 永远不变**，IC 可以只靠比较 shape 指针。

### 字典模式

下面几种情况，对象会换成一个新的唯一 shape（带 `DICTIONARY`），属性移进 `slots` 里的 `NameDictionary`：

- 删除的不是最后加入的那个属性；
- 属性数超过 1020；
- 同一个 shape 上的转换次数超过 64（转换爆炸）；
- 改属性种类时也会这样，但原型对象除外，见下文。

`NameDictionary` 是有序哈希表：开放寻址的索引加一个条目数组，条目按插入顺序排列，保证枚举顺序符合规范。

## 原型、validity cell、protector

### 原型对象

对象第一次被设为别的对象的 `[[Prototype]]`（包括成为某个函数的 `prototype`）时：

1. 复制成一个唯一 shape，加上 `PROTOTYPE_SHAPE` 标志；
2. 分配一个 `ProtoInfo { validity: Member<ValidityCell>, users: WeakList<Object> }`；
3. 把自己登记进它自己原型的 `users` 列表。

这样做有两个好处：原型上的属性改动不会弄乱共享的转换树；原型保持快模式（有描述符，可以缓存槽位）。

### Validity cell

`ValidityCell { valid: Cell<bool> }` 证明的是：**从这个原型往上，整条链上的查找结果仍然成立。**

- **失效规则**：原型对象 P 的任何改动，包括增删或重定义自有属性、改原型、改 elements，都会：
  1. 把 P 的 cell 设为无效，再给 P 换一个新的有效 cell；
  2. 沿 `P.proto_info.users` 递归，对所有以 P 为祖先的原型对象做同样的事；
  3. 让依赖这些 cell 的 T2 代码失效。

  原型对象很少，所以这样的递归代价很小。
- **IC 的检查**（在原型上找到的属性）：比较接收者的 shape，再检查接收者原型的 cell 是否有效，一共两次比较。不需要逐层走原型链，`docs/jit.md` 里 typed array `length` 的三层守卫也可以删掉。
- **遮蔽**：如果接收者自己加了一个同名属性，接收者的 shape 会变，IC 自然不命中。

### Protector

Protector 是 `Context` 上的若干 `ProtectorCell { intact: Cell<bool> }`，每个看守一条“没人动过”的假设：

| protector | 看守的假设 |
|---|---|
| `ArrayIterator` | `Array.prototype[Symbol.iterator]` 和 `%ArrayIteratorPrototype%.next` 是原装的 |
| `ArraySpecies` | `Array.prototype.constructor` 和 `Array[Symbol.species]` 是原装的 |
| `NoElements` | `Array.prototype` 和 `Object.prototype` 上没有索引属性，所以读到空洞可以直接当作 `undefined` |
| `TypedArrayLength` | typed array 的 `length`、`byteLength`、`byteOffset` getter 是原装的，原型链上也没有遮蔽 |
| `StringIterator`、`MapIterator`、`SetIterator` | 对应迭代器的 `next` 和 `@@iterator` 是原装的 |
| `PromiseThen`、`PromiseResolve` | `await` 和 `Promise.resolve` 的快路径成立 |
| `RegExpExec` | `RegExp.prototype.exec` 和各个标志 getter 是原装的 |

规则：

- 被看守的对象的 shape 带 `WATCHED` 标志。改动这类对象的路径一律进入慢路径，慢路径检查改的是不是被看守的键，是就把 protector 置为失效。protector 只能失效一次，不会恢复。
- 解释器的快路径（P70 的迭代器、`push`/`fill` 的快捷方式等）改为检查 protector，不再逐个检查对象。T2 把 protector 记为依赖。

## Elements

```rust
pub enum ElementsKind {
    PackedInt32, HoleyInt32, PackedNumber, HoleyNumber, PackedAny, HoleyAny,
    Dictionary,
    Typed(TypedKind),
    StringWrapper,
    MappedArguments,
}
```

- **存储**：`Elements` 单元是 `{ header, capacity: u32, [Cell<RawValue>; capacity] }`，空洞用 `RawValue::HOLE` 表示。数组的 `length` 放在 `ArrayObject` 里。
- **kind 只能往泛化方向走**：`Int32 → Number → Any`、`Packed → Holey`，太稀疏时变成 `Dictionary`。稀疏的判定：写入下标超过 `length + 1024`，或者容量很大时密度低于 1/2。
  - kind 记在 shape 上，所以改 kind 也是一次 shape 转换。转换会缓存在 shape 上。
  - kind 依然只是类型保证，存储格式不变：一个 `Number` 数组里，int32 和 f64 都是普通的 `RawValue`。
- **写时复制**：字面量数组可以共享一个模板 `Elements`（带 `COW` 标志），第一次写的时候复制。
- **分配站点**（[04-feedback.md](04-feedback.md#反馈向量)）：记住字面量和 `new Array` 最后变成的 kind，下次直接从那个 kind 开始。
- **typed array**：数据在 `ArrayBufferObject.data` 指向的堆外内存里（`SharedArrayBuffer` 的数据是共享的、可原子访问的）。分离和缩小由 `detached`、`byte_length` 体现。JIT 每次访问都读这些字段，规则沿用 `docs/jit.md` 里 typed array 的守卫。

## Slack tracking

- `FunctionObject` 第一次被 `new` 时，生成它的 `initial_shape`：
  - 原型是 `F.prototype`；
  - 对象内容量 = `clamp(sfi.expected_properties + 8, 4, 64)`，其中 `expected_properties` 由 bytecompiler 统计构造函数体内的 `this.x =` 赋值数，加上类字段数。
- `initial_shape.construction_counter` 从 7 开始，每次构造减一。减到 0 时：
  1. 遍历以它为根的转换树，取实际用到的对象内槽位数的最大值；
  2. 把树上所有 shape 的 `inobject_capacity` 和 `instance_words` 收紧到这个值。
- 已经分配的对象保持原来的物理大小。尾部多出来的字是死数据：GC 按 shape 给出的大小处理单元（行标记和复制都是），所以这些字会被丢掉或被覆盖，都是安全的。
- 派生类的实例由基类构造函数分配，用的是 `new.target` 的 `initial_shape`，所以 slack tracking 是按 `new.target` 分别进行的。
- 这是 P78 `AddCache` 的结构性解法：构造函数里的 `this.x = v` 变成“已知转换 + 写对象内槽位”。

## 字面量

- **对象字面量**：如果所有键都是非计算的标识符或字符串，没有 `__proto__:`、展开、getter/setter，也没有重复键，bytecompiler 就生成：

  ```
  CreateObjectLiteral { dst, boilerplate, slot }
  InitInObjectSlot { obj, index, value }   // 每个属性一条
  ```

  第一次执行时，从 realm 的 `Object` 根 shape 沿这些键做转换，得到“字面量 shape”，缓存在反馈槽的分配站点里。以后每次执行都直接用这个 shape 分配对象。

  **为什么不可观察**：用户代码只在计算属性值时运行，而那时还拿不到正在构造的对象；`CreateDataProperty` 作用在一个全新的普通对象上，不会失败，也不会触发 setter。

  不满足条件的字面量走通用路径。
- **数组字面量**：`CreateArrayLiteral { dst, boilerplate, slot }`。容量就是元素个数，kind 取自分配站点；全是常量时用写时复制的模板。

## 宿主对象

```rust
#[repr(C)]
pub struct HostObject {
    header: ObjectHeader,
    class: &'static HostClassDesc,
    data: Box<dyn HostData>,           // off-heap; address stable across moves
}
pub trait HostData: Trace + Any { }
pub struct HostClassDesc {
    pub name: &'static str,
    pub internal_methods: Option<&'static dyn HostInternalMethods>,  // exotic hosts only
}
```

- **verve 兼容**：今天的 `JsObject<T: NativeObject>` 和 `downcast_ref` 映射到 `HostObject`。
  - `data` 是 `Box<HostCell<T>>`，`HostCell` 自带借用标志，所以 `downcast_ref`/`downcast_mut` 的 API 和语义都保持不变。这个借用标志只出现在宿主对象上，不在引擎的热路径上。
  - `&T` 的生命周期跟着 `&JsObject`：持有句柄就保证对象活着，`Box` 的地址也不会变。
- **`HostData` 必须实现 `Trace`**，里面引用 JS 值的字段用 `Member`/`HeapValue`（[01-heap.md](01-heap.md#j1-最大的一块迁移trace-类型的字段)）。
- **奇异宿主对象**（有命名属性的集合、`window` 的命名访问）提供 `HostInternalMethods`；其余宿主对象按普通对象处理。

## `Map` 与 `Set`

- 数据放在一个堆单元 `OrderedTable` 里：条目数组加按哈希分链的索引；删除时留墓碑，按负载整理。
- 键的哈希：
  - 对象用身份哈希；
  - 字符串用内容哈希（缓存在字符串里）；
  - 数字先规范化（`-0` 当作 `+0`，所有 NaN 视为同一个）。
- 迭代期间修改的语义，以及 P61 修过的超线性问题，都要保持。现有测试原样通过。

## 去掉 `GcRefCell`

- 堆对象只通过访问器读写：`Member::get`/`set`，以及 `Cell` 字段的 get/set。访问器不返回指向堆内存的 `&T`，只有 `Gc<'g, T>` 上的只读切片除外，比如 J9a 之后的字符串内容，它的生命周期绑在 `NoGc` 上。
- 由此得到一条规则：**在可能运行 JS 或触发 GC 的调用期间，不持有任何指向堆内存的 Rust 引用。** 这条规则由借用检查器保证，不靠运行时的借用标志。
- 规范算法里“读一个对象，调用用户代码，再写同一个对象”的地方，用 `Local` 持有对象，写之前重新读一遍。
