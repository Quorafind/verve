// Classic JS benchmarks for JIT v2 cross-stage comparison (docs/jit-v2/08-verification.md):
// clean-room, deterministic implementations of Richards, DeltaBlue, RayTrace, NavierStokes and
// Splay, each with an integrity assertion so results match across Node and Verve.
//
//   node classic.js            all tests, one JSON object
//   node classic.js <test>     one test, one JSON object
//   node classic.js --list     the test names, as a JSON array
'use strict';

const TARGET = process.argv[2];
const now = () => performance.now();

let sink;

// ============================================================================================
// 1. Richards: OS task scheduler simulation (objects, state machine, polymorphic dispatch)
// ============================================================================================

const RICHARDS_ID_IDLE = 0;
const RICHARDS_ID_WORKER = 1;
const RICHARDS_ID_HANDLER_A = 2;
const RICHARDS_ID_HANDLER_B = 3;
const RICHARDS_ID_DEVICE_A = 4;
const RICHARDS_ID_DEVICE_B = 5;
const RICHARDS_NUM_TASKS = 6;

const RICHARDS_KIND_DEVICE = 0;
const RICHARDS_KIND_WORK = 1;
const RICHARDS_DATA_SIZE = 4;

const RICHARDS_STATE_RUNNING = 0;
const RICHARDS_STATE_RUNNABLE = 1;
const RICHARDS_STATE_SUSPENDED = 2;
const RICHARDS_STATE_HELD = 4;
const RICHARDS_STATE_SUSPENDED_RUNNABLE = RICHARDS_STATE_SUSPENDED | RICHARDS_STATE_RUNNABLE;
const RICHARDS_STATE_NOT_HELD = ~RICHARDS_STATE_HELD;

class RichardsPacket {
    constructor(link, id, kind) {
        this.link = link;
        this.id = id;
        this.kind = kind;
        this.a1 = 0;
        this.a2 = [0, 0, 0, 0];
    }

    appendTo(queue) {
        this.link = null;
        if (queue === null) return this;
        let tail = queue;
        while (tail.link !== null) tail = tail.link;
        tail.link = this;
        return queue;
    }
}

class RichardsTaskControlBlock {
    constructor(link, id, priority, queue, task) {
        this.link = link;
        this.id = id;
        this.priority = priority;
        this.queue = queue;
        this.task = task;
        this.state = queue === null ? RICHARDS_STATE_SUSPENDED : RICHARDS_STATE_SUSPENDED_RUNNABLE;
    }

    setRunning() {
        this.state = RICHARDS_STATE_RUNNING;
    }

    markAsNotHeld() {
        this.state &= RICHARDS_STATE_NOT_HELD;
    }

    markAsHeld() {
        this.state |= RICHARDS_STATE_HELD;
    }

    isHeldOrSuspended() {
        return (this.state & RICHARDS_STATE_HELD) !== 0 || this.state === RICHARDS_STATE_SUSPENDED;
    }

    markAsSuspended() {
        this.state |= RICHARDS_STATE_SUSPENDED;
    }

    markAsRunnable() {
        this.state |= RICHARDS_STATE_RUNNABLE;
    }

    run() {
        let packet = null;
        if (this.state === RICHARDS_STATE_SUSPENDED_RUNNABLE) {
            packet = this.queue;
            this.queue = packet.link;
            this.state = this.queue === null ? RICHARDS_STATE_RUNNING : RICHARDS_STATE_RUNNABLE;
        }
        return this.task.run(packet);
    }

    checkPriorityAdd(task, packet) {
        if (this.queue === null) {
            this.queue = packet;
            this.markAsRunnable();
            if (this.priority > task.priority) return this;
        } else {
            this.queue = packet.appendTo(this.queue);
        }
        return task;
    }
}

class RichardsIdleTask {
    constructor(scheduler, seed, count) {
        this.scheduler = scheduler;
        this.seed = seed;
        this.count = count;
    }

    run() {
        this.count--;
        if (this.count === 0) return this.scheduler.holdCurrent();
        if ((this.seed & 1) === 0) {
            this.seed = this.seed >> 1;
            return this.scheduler.release(RICHARDS_ID_DEVICE_A);
        }
        this.seed = (this.seed >> 1) ^ 0xd008;
        return this.scheduler.release(RICHARDS_ID_DEVICE_B);
    }
}

class RichardsDeviceTask {
    constructor(scheduler) {
        this.scheduler = scheduler;
        this.pending = null;
    }

    run(packet) {
        if (packet === null) {
            if (this.pending === null) return this.scheduler.suspendCurrent();
            const pkt = this.pending;
            this.pending = null;
            return this.scheduler.queue(pkt);
        }
        this.pending = packet;
        return this.scheduler.holdCurrent();
    }
}

class RichardsWorkerTask {
    constructor(scheduler, targetId, letter) {
        this.scheduler = scheduler;
        this.targetId = targetId;
        this.letter = letter;
        this.checksum = 0;
    }

    run(packet) {
        if (packet === null) return this.scheduler.suspendCurrent();
        this.targetId =
            this.targetId === RICHARDS_ID_HANDLER_A ? RICHARDS_ID_HANDLER_B : RICHARDS_ID_HANDLER_A;
        packet.id = this.targetId;
        packet.a1 = 0;
        for (let i = 0; i < RICHARDS_DATA_SIZE; i++) {
            this.letter++;
            if (this.letter > 26) this.letter = 1;
            packet.a2[i] = this.letter;
            this.checksum = (this.checksum + this.letter) | 0;
        }
        return this.scheduler.queue(packet);
    }
}

class RichardsHandlerTask {
    constructor(scheduler) {
        this.scheduler = scheduler;
        this.workQueue = null;
        this.deviceQueue = null;
    }

    run(packet) {
        if (packet !== null) {
            if (packet.kind === RICHARDS_KIND_WORK) {
                this.workQueue = packet.appendTo(this.workQueue);
            } else {
                this.deviceQueue = packet.appendTo(this.deviceQueue);
            }
        }
        if (this.workQueue !== null) {
            const count = this.workQueue.a1;
            if (count < RICHARDS_DATA_SIZE) {
                if (this.deviceQueue !== null) {
                    const dev = this.deviceQueue;
                    this.deviceQueue = dev.link;
                    dev.a1 = this.workQueue.a2[count];
                    this.workQueue.a1 = count + 1;
                    return this.scheduler.queue(dev);
                }
            } else {
                const work = this.workQueue;
                this.workQueue = work.link;
                return this.scheduler.queue(work);
            }
        }
        return this.scheduler.suspendCurrent();
    }
}

class RichardsScheduler {
    constructor() {
        this.queueCount = 0;
        this.holdCount = 0;
        this.blocks = new Array(RICHARDS_NUM_TASKS).fill(null);
        this.list = null;
        this.currentTcb = null;
        this.currentId = -1;
    }

    addTask(id, priority, queue, task) {
        this.currentTcb = new RichardsTaskControlBlock(this.list, id, priority, queue, task);
        this.list = this.currentTcb;
        this.blocks[id] = this.currentTcb;
    }

    addIdleTask(id, priority, queue, count) {
        this.addTask(id, priority, queue, new RichardsIdleTask(this, 1, count));
        this.currentTcb.setRunning();
    }

    addWorkerTask(id, priority, queue) {
        const task = new RichardsWorkerTask(this, RICHARDS_ID_HANDLER_A, 0);
        this.addTask(id, priority, queue, task);
        return task;
    }

    addHandlerTask(id, priority, queue) {
        this.addTask(id, priority, queue, new RichardsHandlerTask(this));
    }

    addDeviceTask(id, priority, queue) {
        this.addTask(id, priority, queue, new RichardsDeviceTask(this));
    }

    schedule() {
        this.currentTcb = this.list;
        while (this.currentTcb !== null) {
            if (this.currentTcb.isHeldOrSuspended()) {
                this.currentTcb = this.currentTcb.link;
            } else {
                this.currentId = this.currentTcb.id;
                this.currentTcb = this.currentTcb.run();
            }
        }
    }

    release(id) {
        const tcb = this.blocks[id];
        if (tcb === null) return tcb;
        tcb.markAsNotHeld();
        return tcb.priority > this.currentTcb.priority ? tcb : this.currentTcb;
    }

    holdCurrent() {
        this.holdCount++;
        this.currentTcb.markAsHeld();
        return this.currentTcb.link;
    }

    suspendCurrent() {
        this.currentTcb.markAsSuspended();
        return this.currentTcb;
    }

    queue(packet) {
        const tcb = this.blocks[packet.id];
        if (tcb === null) return tcb;
        this.queueCount++;
        packet.link = null;
        packet.id = this.currentId;
        return tcb.checkPriorityAdd(this.currentTcb, packet);
    }
}

const RICHARDS_ROUNDS = 20;
const RICHARDS_IDLE_COUNT = 10000;

function runRichardsOnce() {
    const scheduler = new RichardsScheduler();
    scheduler.addIdleTask(RICHARDS_ID_IDLE, 0, null, RICHARDS_IDLE_COUNT);

    let queue = new RichardsPacket(null, RICHARDS_ID_WORKER, RICHARDS_KIND_WORK);
    queue = new RichardsPacket(queue, RICHARDS_ID_WORKER, RICHARDS_KIND_WORK);
    const worker = scheduler.addWorkerTask(RICHARDS_ID_WORKER, 1000, queue);

    queue = new RichardsPacket(null, RICHARDS_ID_DEVICE_A, RICHARDS_KIND_DEVICE);
    queue = new RichardsPacket(queue, RICHARDS_ID_DEVICE_A, RICHARDS_KIND_DEVICE);
    queue = new RichardsPacket(queue, RICHARDS_ID_DEVICE_A, RICHARDS_KIND_DEVICE);
    scheduler.addHandlerTask(RICHARDS_ID_HANDLER_A, 2000, queue);

    queue = new RichardsPacket(null, RICHARDS_ID_DEVICE_B, RICHARDS_KIND_DEVICE);
    queue = new RichardsPacket(queue, RICHARDS_ID_DEVICE_B, RICHARDS_KIND_DEVICE);
    queue = new RichardsPacket(queue, RICHARDS_ID_DEVICE_B, RICHARDS_KIND_DEVICE);
    scheduler.addHandlerTask(RICHARDS_ID_HANDLER_B, 3000, queue);

    scheduler.addDeviceTask(RICHARDS_ID_DEVICE_A, 4000, null);
    scheduler.addDeviceTask(RICHARDS_ID_DEVICE_B, 5000, null);

    scheduler.schedule();
    if (scheduler.queueCount !== 23246 || scheduler.holdCount !== 9297) {
        throw new Error(
            'richards mismatch: queueCount=' + scheduler.queueCount + ' holdCount=' + scheduler.holdCount,
        );
    }
    return worker.checksum;
}

function benchRichards() {
    let total = 0;
    for (let i = 0; i < RICHARDS_ROUNDS; i++) {
        total = (total + runRichardsOnce()) | 0;
    }
    if (total !== RICHARDS_ROUNDS * 125658) {
        throw new Error('richards checksum mismatch: ' + total);
    }
    sink = total;
}

// ============================================================================================
// 2. DeltaBlue: one-way constraint solver (class hierarchy, planning, polymorphic calls)
// ============================================================================================

class DBStrength {
    constructor(value, name) {
        this.value = value;
        this.name = name;
    }

    static stronger(s1, s2) {
        return s1.value < s2.value;
    }

    static weaker(s1, s2) {
        return s1.value > s2.value;
    }

    static weakestOf(s1, s2) {
        return DBStrength.weaker(s1, s2) ? s1 : s2;
    }

    nextWeaker() {
        return DB_STRENGTH_TABLE[this.value + 1];
    }
}

const DB_REQUIRED = new DBStrength(0, 'required');
const DB_STRONG_PREFERRED = new DBStrength(1, 'strongPreferred');
const DB_PREFERRED = new DBStrength(2, 'preferred');
const DB_STRONG_DEFAULT = new DBStrength(3, 'strongDefault');
const DB_NORMAL = new DBStrength(4, 'normal');
const DB_WEAK_DEFAULT = new DBStrength(5, 'weakDefault');
const DB_WEAKEST = new DBStrength(6, 'weakest');
const DB_STRENGTH_TABLE = [
    DB_REQUIRED,
    DB_STRONG_PREFERRED,
    DB_PREFERRED,
    DB_STRONG_DEFAULT,
    DB_NORMAL,
    DB_WEAK_DEFAULT,
    DB_WEAKEST,
    DB_WEAKEST,
];

const DB_DIR_NONE = 0;
const DB_DIR_BACKWARD = -1;
const DB_DIR_FORWARD = 1;

class DBVariable {
    constructor(name, initialValue) {
        this.name = name;
        this.value = initialValue;
        this.constraints = [];
        this.determinedBy = null;
        this.mark = 0;
        this.walkStrength = DB_WEAKEST;
        this.stay = true;
    }

    addConstraint(c) {
        this.constraints.push(c);
    }

    removeConstraint(c) {
        const list = this.constraints;
        let write = 0;
        for (let i = 0; i < list.length; i++) {
            if (list[i] !== c) list[write++] = list[i];
        }
        list.length = write;
        if (this.determinedBy === c) this.determinedBy = null;
    }
}

class DBConstraint {
    constructor(strength) {
        this.strength = strength;
    }

    addConstraint(planner) {
        this.addToGraph();
        planner.incrementalAdd(this);
    }

    satisfy(mark, planner) {
        this.chooseMethod(mark);
        if (!this.isSatisfied()) {
            if (this.strength === DB_REQUIRED) {
                throw new Error('deltablue: could not satisfy a required constraint');
            }
            return null;
        }
        this.markInputs(mark);
        const out = this.output();
        const overridden = out.determinedBy;
        if (overridden !== null) overridden.markUnsatisfied();
        out.determinedBy = this;
        if (!planner.addPropagate(this, mark)) {
            throw new Error('deltablue: cycle encountered');
        }
        out.mark = mark;
        return overridden;
    }

    destroyConstraint(planner) {
        if (this.isSatisfied()) {
            planner.incrementalRemove(this);
        } else {
            this.removeFromGraph();
        }
    }

    isInput() {
        return false;
    }
}

class DBUnaryConstraint extends DBConstraint {
    constructor(variable, strength, planner) {
        super(strength);
        this.myOutput = variable;
        this.satisfied = false;
        this.addConstraint(planner);
    }

    addToGraph() {
        this.myOutput.addConstraint(this);
        this.satisfied = false;
    }

    chooseMethod(mark) {
        this.satisfied =
            this.myOutput.mark !== mark && DBStrength.stronger(this.strength, this.myOutput.walkStrength);
    }

    isSatisfied() {
        return this.satisfied;
    }

    markInputs() {}

    output() {
        return this.myOutput;
    }

    recalculate() {
        this.myOutput.walkStrength = this.strength;
        this.myOutput.stay = !this.isInput();
        if (this.myOutput.stay) this.execute();
    }

    markUnsatisfied() {
        this.satisfied = false;
    }

    inputsKnown() {
        return true;
    }

    removeFromGraph() {
        if (this.myOutput !== null) this.myOutput.removeConstraint(this);
        this.satisfied = false;
    }
}

class DBStayConstraint extends DBUnaryConstraint {
    execute() {}
}

class DBEditConstraint extends DBUnaryConstraint {
    isInput() {
        return true;
    }

    execute() {}
}

class DBBinaryConstraint extends DBConstraint {
    constructor(v1, v2, strength) {
        super(strength);
        this.v1 = v1;
        this.v2 = v2;
        this.direction = DB_DIR_NONE;
    }

    chooseMethod(mark) {
        if (this.v1.mark === mark) {
            this.direction =
                this.v2.mark !== mark && DBStrength.stronger(this.strength, this.v2.walkStrength)
                    ? DB_DIR_FORWARD
                    : DB_DIR_NONE;
            return;
        }
        if (this.v2.mark === mark) {
            this.direction =
                this.v1.mark !== mark && DBStrength.stronger(this.strength, this.v1.walkStrength)
                    ? DB_DIR_BACKWARD
                    : DB_DIR_NONE;
            return;
        }
        if (DBStrength.weaker(this.v1.walkStrength, this.v2.walkStrength)) {
            this.direction = DBStrength.stronger(this.strength, this.v1.walkStrength)
                ? DB_DIR_BACKWARD
                : DB_DIR_NONE;
        } else {
            this.direction = DBStrength.stronger(this.strength, this.v2.walkStrength)
                ? DB_DIR_FORWARD
                : DB_DIR_NONE;
        }
    }

    addToGraph() {
        this.v1.addConstraint(this);
        this.v2.addConstraint(this);
        this.direction = DB_DIR_NONE;
    }

    isSatisfied() {
        return this.direction !== DB_DIR_NONE;
    }

    markInputs(mark) {
        this.input().mark = mark;
    }

    input() {
        return this.direction === DB_DIR_FORWARD ? this.v1 : this.v2;
    }

    output() {
        return this.direction === DB_DIR_FORWARD ? this.v2 : this.v1;
    }

    recalculate() {
        const inVar = this.input();
        const outVar = this.output();
        outVar.walkStrength = DBStrength.weakestOf(this.strength, inVar.walkStrength);
        outVar.stay = inVar.stay;
        if (outVar.stay) this.execute();
    }

    markUnsatisfied() {
        this.direction = DB_DIR_NONE;
    }

    inputsKnown(mark) {
        const i = this.input();
        return i.mark === mark || i.stay || i.determinedBy === null;
    }

    removeFromGraph() {
        if (this.v1 !== null) this.v1.removeConstraint(this);
        if (this.v2 !== null) this.v2.removeConstraint(this);
        this.direction = DB_DIR_NONE;
    }
}

class DBEqualityConstraint extends DBBinaryConstraint {
    constructor(v1, v2, strength, planner) {
        super(v1, v2, strength);
        this.addConstraint(planner);
    }

    execute() {
        this.output().value = this.input().value;
    }
}

class DBScaleConstraint extends DBBinaryConstraint {
    constructor(src, scale, offset, dest, strength, planner) {
        super(src, dest, strength);
        this.scale = scale;
        this.offset = offset;
        this.addConstraint(planner);
    }

    addToGraph() {
        super.addToGraph();
        this.scale.addConstraint(this);
        this.offset.addConstraint(this);
    }

    removeFromGraph() {
        super.removeFromGraph();
        if (this.scale !== null) this.scale.removeConstraint(this);
        if (this.offset !== null) this.offset.removeConstraint(this);
    }

    markInputs(mark) {
        super.markInputs(mark);
        this.scale.mark = mark;
        this.offset.mark = mark;
    }

    execute() {
        if (this.direction === DB_DIR_FORWARD) {
            this.v2.value = this.v1.value * this.scale.value + this.offset.value;
        } else {
            this.v1.value = Math.trunc((this.v2.value - this.offset.value) / this.scale.value);
        }
    }

    recalculate() {
        const inVar = this.input();
        const outVar = this.output();
        outVar.walkStrength = DBStrength.weakestOf(this.strength, inVar.walkStrength);
        outVar.stay = inVar.stay && this.scale.stay && this.offset.stay;
        if (outVar.stay) this.execute();
    }
}

class DBPlan {
    constructor() {
        this.list = [];
    }

    addConstraint(c) {
        this.list.push(c);
    }

    execute() {
        const list = this.list;
        for (let i = 0; i < list.length; i++) {
            list[i].execute();
        }
    }
}

class DBPlanner {
    constructor() {
        this.currentMark = 0;
    }

    newMark() {
        return ++this.currentMark;
    }

    incrementalAdd(c) {
        const mark = this.newMark();
        let overridden = c.satisfy(mark, this);
        while (overridden !== null) {
            overridden = overridden.satisfy(mark, this);
        }
    }

    incrementalRemove(c) {
        const out = c.output();
        c.markUnsatisfied();
        c.removeFromGraph();
        const unsatisfied = this.removePropagateFrom(out);
        let strength = DB_REQUIRED;
        do {
            for (let i = 0; i < unsatisfied.length; i++) {
                const u = unsatisfied[i];
                if (u.strength === strength) this.incrementalAdd(u);
            }
            strength = strength.nextWeaker();
        } while (strength !== DB_WEAKEST);
    }

    makePlan(sources) {
        const mark = this.newMark();
        const plan = new DBPlan();
        const todo = sources;
        while (todo.length > 0) {
            const c = todo.pop();
            if (c.output().mark !== mark && c.inputsKnown(mark)) {
                plan.addConstraint(c);
                c.output().mark = mark;
                this.addConstraintsConsumingTo(c.output(), todo);
            }
        }
        return plan;
    }

    extractPlanFromConstraints(constraints) {
        const sources = [];
        for (let i = 0; i < constraints.length; i++) {
            const c = constraints[i];
            if (c.isInput() && c.isSatisfied()) sources.push(c);
        }
        return this.makePlan(sources);
    }

    addPropagate(c, mark) {
        const todo = [c];
        while (todo.length > 0) {
            const d = todo.pop();
            if (d.output().mark === mark) {
                this.incrementalRemove(c);
                return false;
            }
            d.recalculate();
            this.addConstraintsConsumingTo(d.output(), todo);
        }
        return true;
    }

    removePropagateFrom(out) {
        out.determinedBy = null;
        out.walkStrength = DB_WEAKEST;
        out.stay = true;
        const unsatisfied = [];
        const todo = [out];
        while (todo.length > 0) {
            const v = todo.pop();
            for (let i = 0; i < v.constraints.length; i++) {
                const c = v.constraints[i];
                if (!c.isSatisfied()) unsatisfied.push(c);
            }
            const determining = v.determinedBy;
            for (let i = 0; i < v.constraints.length; i++) {
                const next = v.constraints[i];
                if (next !== determining && next.isSatisfied()) {
                    next.recalculate();
                    todo.push(next.output());
                }
            }
        }
        return unsatisfied;
    }

    addConstraintsConsumingTo(v, coll) {
        const determining = v.determinedBy;
        const cs = v.constraints;
        for (let i = 0; i < cs.length; i++) {
            const c = cs[i];
            if (c !== determining && c.isSatisfied()) coll.push(c);
        }
    }
}

function dbChange(planner, variable, newValue) {
    const edit = new DBEditConstraint(variable, DB_PREFERRED, planner);
    const plan = planner.extractPlanFromConstraints([edit]);
    for (let i = 0; i < 10; i++) {
        variable.value = newValue;
        plan.execute();
    }
    edit.destroyConstraint(planner);
}

function dbChainTest(n) {
    const planner = new DBPlanner();
    let prev = null;
    let first = null;
    let last = null;
    for (let i = 0; i <= n; i++) {
        const v = new DBVariable('v' + i, 0);
        if (prev !== null) new DBEqualityConstraint(prev, v, DB_REQUIRED, planner);
        if (i === 0) first = v;
        if (i === n) last = v;
        prev = v;
    }
    new DBStayConstraint(last, DB_STRONG_DEFAULT, planner);
    const edit = new DBEditConstraint(first, DB_PREFERRED, planner);
    const plan = planner.extractPlanFromConstraints([edit]);
    let sum = 0;
    for (let i = 0; i < 100; i++) {
        first.value = i;
        plan.execute();
        if (last.value !== i) {
            throw new Error('deltablue chainTest mismatch at ' + i + ': ' + last.value);
        }
        sum += last.value;
    }
    edit.destroyConstraint(planner);
    return sum;
}

function dbProjectionTest(n) {
    const planner = new DBPlanner();
    const scale = new DBVariable('scale', 10);
    const offset = new DBVariable('offset', 1000);
    let src = null;
    let dst = null;
    const dests = [];
    for (let i = 0; i < n; i++) {
        src = new DBVariable('src' + i, i);
        dst = new DBVariable('dst' + i, i);
        dests.push(dst);
        new DBStayConstraint(src, DB_NORMAL, planner);
        new DBScaleConstraint(src, scale, offset, dst, DB_REQUIRED, planner);
    }

    dbChange(planner, src, 17);
    if (dst.value !== 1170) throw new Error('deltablue projection 1 failed: ' + dst.value);

    dbChange(planner, dst, 1050);
    if (src.value !== 5) throw new Error('deltablue projection 2 failed: ' + src.value);

    dbChange(planner, scale, 5);
    let sum = 0;
    for (let i = 0; i < n - 1; i++) {
        const expected = i * 5 + 1000;
        if (dests[i].value !== expected) {
            throw new Error('deltablue projection 3 failed at ' + i + ': ' + dests[i].value);
        }
        sum += dests[i].value;
    }

    dbChange(planner, offset, 2000);
    for (let i = 0; i < n - 1; i++) {
        const expected = i * 5 + 2000;
        if (dests[i].value !== expected) {
            throw new Error('deltablue projection 4 failed at ' + i + ': ' + dests[i].value);
        }
        sum += dests[i].value;
    }
    return sum;
}

const DELTABLUE_ROUNDS = 80;
const DELTABLUE_SIZE = 100;

function benchDeltaBlue() {
    let total = 0;
    for (let i = 0; i < DELTABLUE_ROUNDS; i++) {
        total += dbChainTest(DELTABLUE_SIZE);
        total += dbProjectionTest(DELTABLUE_SIZE);
    }
    // Per round: chainTest sum = 4950, projectionTest sum = sum_{i=0..98}(10i + 3000) = 345510
    const expected = DELTABLUE_ROUNDS * (4950 + 345510);
    if (total !== expected) {
        throw new Error('deltablue checksum mismatch: got ' + total + ', expected ' + expected);
    }
    sink = total;
}

// ============================================================================================
// 3. RayTrace: 3D scalar ray tracer (floating-point vector math, short-lived allocations)
// ============================================================================================

class Vec3 {
    constructor(x, y, z) {
        this.x = x;
        this.y = y;
        this.z = z;
    }

    add(o) {
        return new Vec3(this.x + o.x, this.y + o.y, this.z + o.z);
    }

    sub(o) {
        return new Vec3(this.x - o.x, this.y - o.y, this.z - o.z);
    }

    scale(s) {
        return new Vec3(this.x * s, this.y * s, this.z * s);
    }

    dot(o) {
        return this.x * o.x + this.y * o.y + this.z * o.z;
    }

    length() {
        return Math.sqrt(this.x * this.x + this.y * this.y + this.z * this.z);
    }

    normalize() {
        const inv = 1.0 / this.length();
        return new Vec3(this.x * inv, this.y * inv, this.z * inv);
    }

    reflect(normal) {
        const d = 2.0 * this.dot(normal);
        return new Vec3(this.x - d * normal.x, this.y - d * normal.y, this.z - d * normal.z);
    }
}

class RgbColor {
    constructor(r, g, b) {
        this.r = r;
        this.g = g;
        this.b = b;
    }

    add(o) {
        return new RgbColor(this.r + o.r, this.g + o.g, this.b + o.b);
    }

    scale(s) {
        return new RgbColor(this.r * s, this.g * s, this.b * s);
    }

    mul(o) {
        return new RgbColor(this.r * o.r, this.g * o.g, this.b * o.b);
    }
}

class Ray {
    constructor(origin, dir) {
        this.origin = origin;
        this.dir = dir;
    }

    at(t) {
        return new Vec3(
            this.origin.x + this.dir.x * t,
            this.origin.y + this.dir.y * t,
            this.origin.z + this.dir.z * t,
        );
    }
}

class HitInfo {
    constructor(distance, point, normal, shape) {
        this.distance = distance;
        this.point = point;
        this.normal = normal;
        this.shape = shape;
    }
}

class SolidMaterial {
    constructor(color, reflection, specular) {
        this.color = color;
        this.reflection = reflection;
        this.specular = specular;
    }

    colorAt() {
        return this.color;
    }
}

class CheckerMaterial {
    constructor(colorA, colorB, reflection, specular) {
        this.colorA = colorA;
        this.colorB = colorB;
        this.reflection = reflection;
        this.specular = specular;
    }

    colorAt(point) {
        const cx = Math.floor(point.x * 1.25);
        const cz = Math.floor(point.z * 1.25);
        return ((cx + cz) & 1) === 0 ? this.colorA : this.colorB;
    }
}

class Sphere {
    constructor(center, radius, material) {
        this.center = center;
        this.radius = radius;
        this.radiusSq = radius * radius;
        this.material = material;
    }

    intersect(ray) {
        const oc = ray.origin.sub(this.center);
        const b = oc.dot(ray.dir);
        const c = oc.dot(oc) - this.radiusSq;
        const disc = b * b - c;
        if (disc <= 0) return null;
        const t = -b - Math.sqrt(disc);
        if (t <= 1e-4) return null;
        const point = ray.at(t);
        const normal = point.sub(this.center).scale(1.0 / this.radius);
        return new HitInfo(t, point, normal, this);
    }
}

class Plane {
    constructor(normal, d, material) {
        this.normal = normal.normalize();
        this.d = d;
        this.material = material;
    }

    intersect(ray) {
        const denom = this.normal.dot(ray.dir);
        if (denom >= -1e-6) return null;
        const t = -(this.normal.dot(ray.origin) + this.d) / denom;
        if (t <= 1e-4) return null;
        return new HitInfo(t, ray.at(t), this.normal, this);
    }
}

class PointLight {
    constructor(pos, color) {
        this.pos = pos;
        this.color = color;
    }
}

class RayScene {
    constructor() {
        this.shapes = [
            new Sphere(
                new Vec3(-1.2, 0.2, 4.2),
                1.0,
                new SolidMaterial(new RgbColor(0.85, 0.22, 0.18), 0.35, 0.6),
            ),
            new Sphere(
                new Vec3(1.15, 0.55, 5.1),
                1.35,
                new SolidMaterial(new RgbColor(0.18, 0.55, 0.88), 0.45, 0.7),
            ),
            new Sphere(
                new Vec3(0.05, -0.35, 3.1),
                0.45,
                new SolidMaterial(new RgbColor(0.25, 0.82, 0.35), 0.25, 0.5),
            ),
            new Plane(
                new Vec3(0, 1, 0),
                0.8,
                new CheckerMaterial(
                    new RgbColor(0.9, 0.9, 0.86),
                    new RgbColor(0.14, 0.16, 0.2),
                    0.2,
                    0.2,
                ),
            ),
        ];
        this.lights = [
            new PointLight(new Vec3(-4.0, 6.5, 1.0), new RgbColor(0.95, 0.92, 0.88)),
            new PointLight(new Vec3(4.5, 4.0, 2.5), new RgbColor(0.45, 0.52, 0.65)),
        ];
        this.ambient = new RgbColor(0.08, 0.09, 0.11);
        this.hitCount = 0;
    }

    findClosest(ray) {
        let closest = null;
        let bestDist = 1e9;
        const shapes = this.shapes;
        for (let i = 0; i < shapes.length; i++) {
            const hit = shapes[i].intersect(ray);
            if (hit !== null && hit.distance < bestDist) {
                bestDist = hit.distance;
                closest = hit;
            }
        }
        return closest;
    }

    isOccluded(origin, dir, maxDist) {
        const shadowRay = new Ray(origin, dir);
        const shapes = this.shapes;
        for (let i = 0; i < shapes.length; i++) {
            const hit = shapes[i].intersect(shadowRay);
            if (hit !== null && hit.distance < maxDist) return true;
        }
        return false;
    }

    trace(ray, depth) {
        const hit = this.findClosest(ray);
        if (hit === null) {
            const t = 0.5 * (ray.dir.y + 1.0);
            return new RgbColor(0.55 - 0.35 * t, 0.72 - 0.32 * t, 0.95 - 0.2 * t);
        }
        this.hitCount++;

        const mat = hit.shape.material;
        const baseColor = mat.colorAt(hit.point);
        let color = baseColor.mul(this.ambient);
        const biasOrigin = hit.point.add(hit.normal.scale(1e-3));

        const lights = this.lights;
        for (let i = 0; i < lights.length; i++) {
            const light = lights[i];
            const toLight = light.pos.sub(hit.point);
            const dist = toLight.length();
            const lDir = toLight.scale(1.0 / dist);
            const nDotL = hit.normal.dot(lDir);
            if (nDotL <= 0) continue;
            if (this.isOccluded(biasOrigin, lDir, dist)) continue;

            const atten = 1.0 / (1.0 + 0.015 * dist * dist);
            const diffuse = baseColor.mul(light.color).scale(nDotL * atten);
            color = color.add(diffuse);

            if (mat.specular > 0) {
                const refl = lDir.scale(-1.0).reflect(hit.normal);
                const specDot = -refl.dot(ray.dir);
                if (specDot > 0) {
                    const s2 = specDot * specDot;
                    const s4 = s2 * s2;
                    const s8 = s4 * s4;
                    color = color.add(light.color.scale(mat.specular * s8 * atten));
                }
            }
        }

        if (mat.reflection > 0 && depth < 3) {
            const reflDir = ray.dir.reflect(hit.normal).normalize();
            const reflColor = this.trace(new Ray(biasOrigin, reflDir), depth + 1);
            color = color.scale(1.0 - mat.reflection).add(reflColor.scale(mat.reflection));
        }
        return color;
    }
}

const RAYTRACE_WIDTH = 128;
const RAYTRACE_HEIGHT = 128;

function benchRayTrace() {
    const scene = new RayScene();
    const eye = new Vec3(0.0, 0.85, -1.2);
    const invW = 1.0 / RAYTRACE_WIDTH;
    const invH = 1.0 / RAYTRACE_HEIGHT;

    let lumSum = 0.0;
    for (let y = 0; y < RAYTRACE_HEIGHT; y++) {
        const ny = 1.0 - 2.0 * (y + 0.5) * invH;
        for (let x = 0; x < RAYTRACE_WIDTH; x++) {
            const nx = 2.0 * (x + 0.5) * invW - 1.0;
            const dir = new Vec3(nx * 0.72, ny * 0.72 - 0.1, 1.0).normalize();
            const c = scene.trace(new Ray(eye, dir), 0);
            const r = c.r < 0 ? 0 : c.r > 1 ? 1 : c.r;
            const g = c.g < 0 ? 0 : c.g > 1 ? 1 : c.g;
            const b = c.b < 0 ? 0 : c.b > 1 ? 1 : c.b;
            lumSum += r * 0.299 + g * 0.587 + b * 0.114;
        }
    }

    const expectedHits = 15634;
    const expectedLum = 6308.104893;
    if (scene.hitCount !== expectedHits || Math.abs(lumSum - expectedLum) > 1e-4) {
        throw new Error(
            'raytrace mismatch: hits=' + scene.hitCount + ' lum=' + lumSum.toFixed(6),
        );
    }
    sink = lumSum;
}

// ============================================================================================
// 4. NavierStokes: 2D incompressible fluid grid solver (Float64Array dense floating-point)
// ============================================================================================

class FluidSolver {
    constructor(n) {
        this.n = n;
        this.row = n + 2;
        const size = this.row * this.row;
        this.size = size;
        this.dt = 0.1;
        this.diff = 0.0002;
        this.visc = 0.0001;
        this.iterations = 10;

        this.u = new Float64Array(size);
        this.v = new Float64Array(size);
        this.uPrev = new Float64Array(size);
        this.vPrev = new Float64Array(size);
        this.dens = new Float64Array(size);
        this.densPrev = new Float64Array(size);
    }

    setBnd(b, x) {
        const n = this.n;
        const row = this.row;
        for (let i = 1; i <= n; i++) {
            x[i] = b === 2 ? -x[i + row] : x[i + row];
            x[i + (n + 1) * row] = b === 2 ? -x[i + n * row] : x[i + n * row];
            x[i * row] = b === 1 ? -x[1 + i * row] : x[1 + i * row];
            x[n + 1 + i * row] = b === 1 ? -x[n + i * row] : x[n + i * row];
        }
        x[0] = 0.5 * (x[1] + x[row]);
        x[(n + 1) * row] = 0.5 * (x[1 + (n + 1) * row] + x[n * row]);
        x[n + 1] = 0.5 * (x[n] + x[n + 1 + row]);
        x[n + 1 + (n + 1) * row] = 0.5 * (x[n + (n + 1) * row] + x[n + 1 + n * row]);
    }

    addSource(x, s, dt) {
        const size = this.size;
        for (let i = 0; i < size; i++) {
            x[i] += dt * s[i];
        }
    }

    linSolve(b, x, x0, a, c) {
        const n = this.n;
        const row = this.row;
        const invC = 1.0 / c;
        const iters = this.iterations;
        for (let k = 0; k < iters; k++) {
            for (let j = 1; j <= n; j++) {
                let idx = j * row + 1;
                for (let i = 1; i <= n; i++) {
                    x[idx] =
                        (x0[idx] + a * (x[idx - 1] + x[idx + 1] + x[idx - row] + x[idx + row])) *
                        invC;
                    idx++;
                }
            }
            this.setBnd(b, x);
        }
    }

    diffuse(b, x, x0, rate, dt) {
        const a = dt * rate * this.n * this.n;
        this.linSolve(b, x, x0, a, 1.0 + 4.0 * a);
    }

    advect(b, d, d0, u, v, dt) {
        const n = this.n;
        const row = this.row;
        const dt0 = dt * n;
        const limit = n + 0.5;
        for (let j = 1; j <= n; j++) {
            let idx = j * row + 1;
            for (let i = 1; i <= n; i++) {
                let x = i - dt0 * u[idx];
                let y = j - dt0 * v[idx];
                if (x < 0.5) x = 0.5;
                else if (x > limit) x = limit;
                if (y < 0.5) y = 0.5;
                else if (y > limit) y = limit;

                const i0 = x | 0;
                const i1 = i0 + 1;
                const j0 = y | 0;
                const j1 = j0 + 1;
                const s1 = x - i0;
                const s0 = 1.0 - s1;
                const t1 = y - j0;
                const t0 = 1.0 - t1;

                const base0 = j0 * row;
                const base1 = j1 * row;
                d[idx] =
                    s0 * (t0 * d0[base0 + i0] + t1 * d0[base1 + i0]) +
                    s1 * (t0 * d0[base0 + i1] + t1 * d0[base1 + i1]);
                idx++;
            }
        }
        this.setBnd(b, d);
    }

    project(u, v, p, div) {
        const n = this.n;
        const row = this.row;
        const h = -0.5 / n;
        for (let j = 1; j <= n; j++) {
            let idx = j * row + 1;
            for (let i = 1; i <= n; i++) {
                div[idx] = h * (u[idx + 1] - u[idx - 1] + v[idx + row] - v[idx - row]);
                p[idx] = 0.0;
                idx++;
            }
        }
        this.setBnd(0, div);
        this.setBnd(0, p);
        this.linSolve(0, p, div, 1.0, 4.0);

        const halfN = 0.5 * n;
        for (let j = 1; j <= n; j++) {
            let idx = j * row + 1;
            for (let i = 1; i <= n; i++) {
                u[idx] -= halfN * (p[idx + 1] - p[idx - 1]);
                v[idx] -= halfN * (p[idx + row] - p[idx - row]);
                idx++;
            }
        }
        this.setBnd(1, u);
        this.setBnd(2, v);
    }

    injectImpulse(frame) {
        const n = this.n;
        const row = this.row;
        this.uPrev.fill(0.0);
        this.vPrev.fill(0.0);
        this.densPrev.fill(0.0);

        const cx = ((n >> 1) + ((frame * 3) % 9) - 4) | 0;
        const cy = ((n >> 1) + ((frame * 5) % 9) - 4) | 0;
        const dirX = (frame & 1) === 0 ? 18.0 : -15.0;
        const dirY = (frame & 2) === 0 ? 14.0 : -16.0;
        for (let dy = -2; dy <= 2; dy++) {
            for (let dx = -2; dx <= 2; dx++) {
                const idx = (cy + dy) * row + (cx + dx);
                this.densPrev[idx] = 12.0;
                this.uPrev[idx] = dirX;
                this.vPrev[idx] = dirY;
            }
        }
    }

    step(frame) {
        this.injectImpulse(frame);

        // Velocity step
        this.addSource(this.u, this.uPrev, this.dt);
        this.addSource(this.v, this.vPrev, this.dt);
        let tmp = this.uPrev;
        this.uPrev = this.u;
        this.u = tmp;
        this.diffuse(1, this.u, this.uPrev, this.visc, this.dt);

        tmp = this.vPrev;
        this.vPrev = this.v;
        this.v = tmp;
        this.diffuse(2, this.v, this.vPrev, this.visc, this.dt);

        this.project(this.u, this.v, this.uPrev, this.vPrev);

        tmp = this.uPrev;
        this.uPrev = this.u;
        this.u = tmp;
        tmp = this.vPrev;
        this.vPrev = this.v;
        this.v = tmp;
        this.advect(1, this.u, this.uPrev, this.uPrev, this.vPrev, this.dt);
        this.advect(2, this.v, this.vPrev, this.uPrev, this.vPrev, this.dt);
        this.project(this.u, this.v, this.uPrev, this.vPrev);

        // Density step
        this.addSource(this.dens, this.densPrev, this.dt);
        tmp = this.densPrev;
        this.densPrev = this.dens;
        this.dens = tmp;
        this.diffuse(0, this.dens, this.densPrev, this.diff, this.dt);
        tmp = this.densPrev;
        this.densPrev = this.dens;
        this.dens = tmp;
        this.advect(0, this.dens, this.densPrev, this.u, this.v, this.dt);
    }
}

const NS_GRID = 48;
const NS_FRAMES = 6;

function benchNavierStokes() {
    const solver = new FluidSolver(NS_GRID);
    for (let f = 0; f < NS_FRAMES; f++) {
        solver.step(f);
    }
    let densSum = 0.0;
    let velSum = 0.0;
    const dens = solver.dens;
    const u = solver.u;
    const v = solver.v;
    for (let i = 0; i < solver.size; i++) {
        densSum += dens[i];
        velSum += u[i] * u[i] + v[i] * v[i];
    }
    const expectedDens = 243.282602;
    const expectedVel = 61.490760;
    if (
        !Number.isFinite(densSum) ||
        Math.abs(densSum - expectedDens) > 1e-4 ||
        Math.abs(velSum - expectedVel) > 1e-4
    ) {
        throw new Error(
            'navierstokes mismatch: dens=' + densSum.toFixed(6) + ' vel=' + velSum.toFixed(6),
        );
    }
    sink = densSum + velSum;
}

// ============================================================================================
// 5. Splay: splay tree churn with tree payloads (young/old generation GC pressure)
// ============================================================================================

class SplayRng {
    constructor(seed) {
        this.state = seed >>> 0;
    }

    nextInt() {
        let x = this.state;
        x ^= x << 13;
        x ^= x >>> 17;
        x ^= x << 5;
        this.state = x >>> 0;
        return this.state;
    }
}

function makePayloadTree(depth, tag) {
    if (depth === 0) {
        return {
            array: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
            string: 'String for key ' + tag + ' in leaf node',
        };
    }
    return {
        left: makePayloadTree(depth - 1, tag),
        right: makePayloadTree(depth - 1, tag),
    };
}

class SplayNode {
    constructor(key, value) {
        this.key = key;
        this.value = value;
        this.left = null;
        this.right = null;
    }
}

class SplayTree {
    constructor() {
        this.root = null;
    }

    splay(key) {
        if (this.root === null) return;
        const dummy = new SplayNode(0, null);
        let left = dummy;
        let right = dummy;
        let current = this.root;
        while (true) {
            if (key < current.key) {
                if (current.left === null) break;
                if (key < current.left.key) {
                    const tmp = current.left;
                    current.left = tmp.right;
                    tmp.right = current;
                    current = tmp;
                    if (current.left === null) break;
                }
                right.left = current;
                right = current;
                current = current.left;
            } else if (key > current.key) {
                if (current.right === null) break;
                if (key > current.right.key) {
                    const tmp = current.right;
                    current.right = tmp.left;
                    tmp.left = current;
                    current = tmp;
                    if (current.right === null) break;
                }
                left.right = current;
                left = current;
                current = current.right;
            } else {
                break;
            }
        }
        left.right = current.left;
        right.left = current.right;
        current.left = dummy.right;
        current.right = dummy.left;
        this.root = current;
    }

    insert(key, value) {
        if (this.root === null) {
            this.root = new SplayNode(key, value);
            return true;
        }
        this.splay(key);
        if (this.root.key === key) return false;
        const node = new SplayNode(key, value);
        if (key > this.root.key) {
            node.left = this.root;
            node.right = this.root.right;
            this.root.right = null;
        } else {
            node.right = this.root;
            node.left = this.root.left;
            this.root.left = null;
        }
        this.root = node;
        return true;
    }

    find(key) {
        if (this.root === null) return null;
        this.splay(key);
        return this.root.key === key ? this.root : null;
    }

    findGreatestLessThan(key) {
        if (this.root === null) return null;
        this.splay(key);
        if (this.root.key < key) return this.root;
        if (this.root.left === null) return null;
        let current = this.root.left;
        while (current.right !== null) current = current.right;
        return current;
    }

    remove(key) {
        if (this.root === null) return null;
        this.splay(key);
        if (this.root.key !== key) return null;
        const removed = this.root;
        if (this.root.left === null) {
            this.root = this.root.right;
        } else {
            const right = this.root.right;
            this.root = this.root.left;
            this.splay(key);
            this.root.right = right;
        }
        return removed;
    }

    verifyAndChecksum() {
        const stack = [];
        let current = this.root;
        let count = 0;
        let prev = -1;
        let checksum = 0;
        while (current !== null || stack.length > 0) {
            while (current !== null) {
                stack.push(current);
                current = current.left;
            }
            current = stack.pop();
            if (count > 0 && current.key <= prev) {
                throw new Error('splay ordering violated: ' + prev + ' >= ' + current.key);
            }
            prev = current.key;
            checksum = (checksum + (current.key & 0xffff)) | 0;
            count++;
            current = current.right;
        }
        return { count, checksum };
    }
}

const SPLAY_TREE_SIZE = 2000;
const SPLAY_PAYLOAD_DEPTH = 4;
const SPLAY_CHURN_ROUNDS = 400;
const SPLAY_MODS_PER_ROUND = 4;

function benchSplay() {
    const rng = new SplayRng(0x12345678);
    const tree = new SplayTree();

    let inserted = 0;
    while (inserted < SPLAY_TREE_SIZE) {
        const key = rng.nextInt();
        if (tree.insert(key, makePayloadTree(SPLAY_PAYLOAD_DEPTH, key))) {
            inserted++;
        }
    }

    let foundCount = 0;
    for (let r = 0; r < SPLAY_CHURN_ROUNDS; r++) {
        for (let m = 0; m < SPLAY_MODS_PER_ROUND; m++) {
            let key = rng.nextInt();
            while (!tree.insert(key, makePayloadTree(SPLAY_PAYLOAD_DEPTH, key))) {
                key = rng.nextInt();
            }
            const victim = tree.findGreatestLessThan(rng.nextInt());
            if (victim !== null) {
                const removed = tree.remove(victim.key);
                if (removed !== null) foundCount++;
            } else {
                const head = tree.find(key);
                if (head !== null) {
                    tree.remove(head.key);
                    foundCount++;
                }
            }
        }
    }

    const stats = tree.verifyAndChecksum();
    if (stats.count !== SPLAY_TREE_SIZE || foundCount !== SPLAY_CHURN_ROUNDS * SPLAY_MODS_PER_ROUND) {
        throw new Error(
            'splay size mismatch: count=' + stats.count + ' removed=' + foundCount,
        );
    }
    const expectedChecksum = 65046680;
    if (stats.checksum !== expectedChecksum) {
        throw new Error('splay checksum mismatch: got ' + stats.checksum);
    }
    sink = stats.checksum;
}

// ============================================================================================
// Driver (identical CLI protocol to bench.js)
// ============================================================================================

const tests = {
    richards: benchRichards,
    deltablue: benchDeltaBlue,
    raytrace: benchRayTrace,
    navierstokes: benchNavierStokes,
    splay: benchSplay,
};

if (TARGET === '--list') {
    console.log(JSON.stringify(Object.keys(tests)));
} else {
    const names = TARGET ? [TARGET] : Object.keys(tests);
    const out = {};
    for (const name of names) {
        const test = tests[name];
        if (test === undefined) {
            console.error('unknown test: ' + name);
            process.exit(2);
        }
        test();
        const t0 = now();
        test();
        const t1 = now();
        out[name] = +(t1 - t0).toFixed(1);
    }
    console.log(JSON.stringify(out));
}
