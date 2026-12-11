// Runs the built language server as a page would: one instance kept for the
// editor, spoken to in LSP through its one export, and a new instance for
// each run. It proves what the native tests cannot: that wasm checks with no
// threads, finds the bundled libraries inside the wasm file, waits before
// checking a change, survives a runaway recursion in a constant, runs
// programs, and answers hover, definition, completion, references, rename,
// semantic tokens and code actions.
// node crates/driver/browser/smoke.mjs <browser.wasm>
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const module = await WebAssembly.compile(readFileSync(process.argv[2]));

const SUCCESS = 0;
const NO_SUCH_FILE_DESCRIPTOR = 8;
const NOT_SUPPORTED = 52;

// A new instance of the server, whose `receive` takes a message (none to
// say a wait has passed) and gives back what it says: `messages` and `wait`.
// The few system calls it makes are answered as a page answers them: stdin
// holds the message, stdout collects the answer, and there is no disk.
async function server() {
    let memory;
    let stdin = new Uint8Array();
    let stdout = [];
    const bytes = (at, length) => new Uint8Array(memory.buffer, at, length);
    const view = () => new DataView(memory.buffer);
    const imports = {
        fd_read(fd, buffers, count, read) {
            if (fd !== 0) return NO_SUCH_FILE_DESCRIPTOR;
            let total = 0;
            for (let index = 0; index < count; index++) {
                const at = view().getUint32(buffers + index * 8, true);
                const room = view().getUint32(buffers + index * 8 + 4, true);
                const piece = stdin.subarray(0, room);
                bytes(at, piece.length).set(piece);
                stdin = stdin.subarray(piece.length);
                total += piece.length;
            }
            view().setUint32(read, total, true);
            return SUCCESS;
        },
        fd_write(fd, buffers, count, written) {
            let total = 0;
            for (let index = 0; index < count; index++) {
                const at = view().getUint32(buffers + index * 8, true);
                const length = view().getUint32(buffers + index * 8 + 4, true);
                const text = bytes(at, length).slice();
                if (fd === 1) stdout.push(text);
                else process.stderr.write(text);
                total += length;
            }
            view().setUint32(written, total, true);
            return SUCCESS;
        },
        random_get(at, length) {
            crypto.getRandomValues(bytes(at, length));
            return SUCCESS;
        },
        clock_time_get(_clock, _precision, time) {
            view().setBigUint64(time, process.hrtime.bigint(), true);
            return SUCCESS;
        },
        environ_sizes_get(count, size) {
            view().setUint32(count, 0, true);
            view().setUint32(size, 0, true);
            return SUCCESS;
        },
        environ_get: () => SUCCESS,
        sched_yield: () => SUCCESS,
        fd_close: () => SUCCESS,
        fd_prestat_get: () => NO_SUCH_FILE_DESCRIPTOR,
        fd_prestat_dir_name: () => NO_SUCH_FILE_DESCRIPTOR,
        fd_fdstat_get: () => NO_SUCH_FILE_DESCRIPTOR,
        fd_filestat_get: () => NO_SUCH_FILE_DESCRIPTOR,
        fd_readdir: () => NO_SUCH_FILE_DESCRIPTOR,
        path_filestat_get: () => NOT_SUPPORTED,
        path_open: () => NOT_SUPPORTED,
        proc_exit(code) {
            throw new Error(`the server exited with ${code}`);
        },
    };
    const instance = await WebAssembly.instantiate(module, { wasi_snapshot_preview1: imports });
    memory = instance.exports.memory;
    return (message) => {
        stdin = new TextEncoder().encode(message === undefined ? "" : JSON.stringify(message));
        stdout = [];
        instance.exports.receive();
        return JSON.parse(Buffer.concat(stdout).toString("utf8"));
    };
}

const receive = await server();
let nextId = 1;
// The answer to the request `method`, and what else the server sent with it.
function request(method, params) {
    const id = nextId++;
    const { messages } = receive({ jsonrpc: "2.0", id, method, params });
    const answer = messages.find((message) => message.id === id);
    assert.ok(answer, `${method} was not answered`);
    return { answer, sent: messages.filter((message) => message !== answer) };
}
const notify = (method, params) => receive({ jsonrpc: "2.0", method, params });
// The diagnostics each file was published with, by its URI.
const published = (messages) => Object.fromEntries(messages
    .filter((message) => message.method === "textDocument/publishDiagnostics")
    .map(({ params }) => [params.uri, params.diagnostics]));

const uri = (file) => `file:///playground/${file}`;
const open = (file, text, version = 1) => notify("textDocument/didOpen", {
    textDocument: { uri: uri(file), languageId: "peeper", version, text },
});
const at = (file, line, character) => ({
    textDocument: { uri: uri(file) },
    position: { line, character },
});

const { answer: started } = request("initialize", {
    capabilities: { textDocument: { completion: { completionItem: { snippetSupport: true } } } },
});
assert.ok(started.result.capabilities.renameProvider);
notify("initialized", {});

open("peeper.toml", 'name = "playground"\n');
open("src/other.peep", "fn Value() -> i32 {\n    return true;\n}\n");
const main = 'import "playground:other";\nstruct Point { x: i32 }\n' +
    "fn Point::shift(&self, by: i32) -> i32 { return self.x + by; }\n" +
    "fn main() {\n    let p = Point::{ x = 1 };\n    let count = other::Value() + p.shift(2);\n}\n";
const opened = open("src/main.peep", main);
const [mismatch] = published(opened.messages)[uri("src/other.peep")];
assert.equal(mismatch.code, "T0001");
assert.deepEqual(mismatch.range, { start: { line: 1, character: 11 }, end: { line: 1, character: 15 } });
assert.equal(opened.wait, null, "an open is checked at once");

// A project file that gives no project is reported on itself, until fixed.
const badName = open("peeper.toml", 'name = "my-app"\n', 2);
const [badProject] = published(badName.messages)[uri("peeper.toml")];
assert.equal(badProject.code, "M0007");
assert.deepEqual(published(open("peeper.toml", 'name = "playground"\n', 3).messages)[uri("peeper.toml")], []);

// A change waits, then is checked when the page calls back.
const changed = notify("textDocument/didChange", {
    textDocument: { uri: uri("src/other.peep"), version: 2 },
    contentChanges: [{ text: "fn Value() -> i32 {\n    return 1;\n}\n" }],
});
assert.deepEqual(changed.messages, []);
assert.ok(changed.wait > 0 && changed.wait <= 200, `${changed.wait}`);
await new Promise((resolve) => setTimeout(resolve, changed.wait + 5));
const checked = receive();
assert.deepEqual(published(checked.messages)[uri("src/other.peep")], []);
assert.equal(checked.wait, null);

// A run's calls use no host stack, so this is the same error as natively.
const recursion = open("src/deep.peep", "fn f(n: i32) -> i32 {\n    return f(n + 1);\n}\nconst X: i32 = f(0);\n");
const [deep] = published(recursion.messages)[uri("src/deep.peep")];
assert.equal(deep.code, "T0044");
assert.equal(deep.relatedInformation[0].message, "this went 100000 calls deep");

// Hover and go to definition: a call's copy, and a name in another file.
const hover = request("textDocument/hover", at("src/main.peep", 5, 23)).answer.result;
assert.match(hover.contents.value, /fn Value\(\) -> i32/);
const definition = request("textDocument/definition", at("src/main.peep", 5, 23)).answer.result;
assert.equal(definition.uri, uri("src/other.peep"));
assert.deepEqual(definition.range.start, { line: 0, character: 3 });

// Completion of a member, with a snippet for a method's parameters.
notify("textDocument/didChange", {
    textDocument: { uri: uri("src/main.peep"), version: 2 },
    contentChanges: [{ text: main.replace("    let count", "    p.\n    let count") }],
});
const members = request("textDocument/completion", at("src/main.peep", 5, 6)).answer.result;
assert.deepEqual(members.find(({ label }) => label === "x").detail, "x: i32");
assert.equal(members.find(({ label }) => label === "shift").textEdit.newText, "shift(${1:by})$0");
open("src/main.peep", main, 3);

// References, rename, tokens and a quick fix read what the check kept.
const references = request("textDocument/references", {
    ...at("src/main.peep", 5, 23), context: { includeDeclaration: true },
}).answer.result;
assert.equal(references.length, 2);
const rename = request("textDocument/rename", { ...at("src/main.peep", 5, 23), newName: "Total" });
assert.equal(Object.values(rename.answer.result.changes).flat().length, 2);
const clash = request("textDocument/rename", { ...at("src/main.peep", 5, 8), newName: "p" });
assert.match(clash.answer.error.message, /a name already/);
const tokens = request("textDocument/semanticTokens/full", { textDocument: { uri: uri("src/main.peep") } });
assert.ok(tokens.answer.result.data.length >= 5 * 8, "every name colored");
const typo = open("src/typo.peep", "fn Typo() {\n    let count = 1;\n    let more = cout;\n}\n");
const [unknown] = published(typo.messages)[uri("src/typo.peep")];
const actions = request("textDocument/codeAction", {
    textDocument: { uri: uri("src/typo.peep") }, range: unknown.range, context: { diagnostics: [unknown] },
}).answer.result;
assert.equal(actions[0].title, "did you mean `count`?");

// A run, on an instance of its own, with no backend or linker.
const project = (text) => ({ "peeper.toml": 'name = "playground"\n', "src/main.peep": text });
const execute = async (text) => {
    const runner = await server();
    const { messages } = runner({ jsonrpc: "2.0", id: 1, method: "peeper/run", params: { files: project(text) } });
    return messages[0].result;
};
// An address past 32 bits must not wrap round to memory the run owns.
const wrapped = await execute(
    'fn text() -> &cstr {\n    return c"abcd";\n}\nfn main() {\n    let held = text();\n    let mut far: u64 = 5368709120;\n    let p = @far as **i32;\n    unsafe println(p.*.*);\n}\n',
);
assert.equal(wrapped.run.exit_code, 101);
assert.match(wrapped.run.output[0].text, /^panic: this reads or writes memory the program does not own\n/);
const ran = await execute(
    'struct Point { x: i32, y: f64 }\nfn main() -> i32 {\n    let point = Point::{ x = 1, y = 2.5 };\n    let pair: [2]i32 = [3, 4];\n    println(point.x, point.y, pair[0], pair[1], 340282366920938463463374607431768211455u128);\n    return 7;\n}\n',
);
assert.deepEqual(ran, {
    diagnostics: "",
    run: {
        output: [{ stream: "stdout", text: "1 2.5 3 4 340282366920938463463374607431768211455\n" }],
        exit_code: 7,
    },
});
const failed = await execute("fn main() {\n    let x: i32 = true;\n}\n");
assert.match(failed.diagnostics, /\[T0001\]/);
assert.match(failed.diagnostics, /src\/main\.peep:2:18/);
assert.equal(failed.run, null);

console.log("the wasm language server checked, waited, ran the programs and answered editor requests");
