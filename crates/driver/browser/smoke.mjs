// Runs the built checker as a page would, with Node's WASI. It proves what the
// native tests cannot: that wasm loads two files with no threads, finds the core
// library inside the wasm file, survives a runaway recursion in a constant,
// runs a program, and answers hover, definition, completion, references,
// rename and semantic tokens.
// node crates/driver/browser/smoke.mjs <browser.wasm>
import assert from "node:assert/strict";
import { closeSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setFlagsFromString } from "node:v8";
import { WASI } from "node:wasi";

// Node 22 can collect garbage inside a WASI call made as a V8 fast call, and
// segfault walking the stack (nodejs/node#46777, #53087, closed unfixed).
// Without fast calls each WASI call takes the ordinary path, where that is
// safe. shortcut: drop this once no supported Node crashes without it.
setFlagsFromString("--no-turbo-fast-api-calls");

const module = await WebAssembly.compile(readFileSync(process.argv[2]));

// What `request` gives, in a new instance, as a page runs it.
async function send(request) {
    const folder = mkdtempSync(join(tmpdir(), "peeper-browser-"));
    const input = join(folder, "input.json");
    const output = join(folder, "output.json");
    writeFileSync(input, JSON.stringify(request));
    const stdin = openSync(input, "r");
    const stdout = openSync(output, "w");
    const wasi = new WASI({ version: "preview1", stdin, stdout, returnOnExit: true });
    const code = wasi.start(await WebAssembly.instantiate(module, wasi.getImportObject()));
    closeSync(stdin);
    closeSync(stdout);
    const found = JSON.parse(readFileSync(output, "utf8"));
    rmSync(folder, { recursive: true });
    assert.equal(code, 0);
    return found;
}

// The project of `files`, each a path in `src` and its text.
const project = (files) => ({
    "peeper.toml": 'name = "playground"\n',
    ...Object.fromEntries(Object.entries(files).map(([name, text]) => [`src/${name}`, text])),
});
const check = (files) => send({ files: project(files) });
const execute = (files) => send({ run: true, files: project(files) });

const [mismatch] = await check({
    "main.peep": 'import "playground:other";\nfn main() {\n    other::Value();\n}\n',
    "other.peep": "fn Value() -> i32 {\n    return true;\n}\n",
});
assert.equal(mismatch.code, "T0001");
assert.equal(mismatch.place.file, "src/other.peep");
assert.deepEqual(mismatch.place.start, { line: 2, column: 12 });
assert.deepEqual(mismatch.place.end, { line: 2, column: 16 });

// A run's calls use no host stack, so this is the same error as natively.
const [recursion] = await check({
    "main.peep": "fn f(n: i32) -> i32 {\n    return f(n + 1);\n}\nconst X: i32 = f(0);\nfn main() {}\n",
});
assert.equal(recursion.code, "T0044");
assert.equal(recursion.related[0].message, "this went 100000 calls deep");

// An address past 32 bits must not wrap round to memory the run owns.
const wrapped = await execute({
    "main.peep":
        'fn text() -> &cstr {\n    return c"abcd";\n}\nfn main() {\n    let held = text();\n    let mut far: u64 = 5368709120;\n    let p = @far as **i32;\n    println(p.*.*);\n}\n',
});
assert.equal(wrapped.run.exit_code, 101);
assert.match(wrapped.run.output[0].text, /^panic: this reads or writes memory the program does not own\n/);

// A program runs with what it printed, with no backend or linker.
const { diagnostics, run } = await execute({
    "main.peep":
        'struct Point { x: i32, y: f64 }\nfn main() -> i32 {\n    let point = Point::{ x = 1, y = 2.5 };\n    let pair = [2]i32{3, 4};\n    println(point.x, point.y, pair[0], pair[1], 340282366920938463463374607431768211455u128);\n    return 7;\n}\n',
});
assert.equal(diagnostics, "");
assert.deepEqual(run, {
    output: [
        {
            stream: "stdout",
            text: "1 2.5 3 4 340282366920938463463374607431768211455\n",
        },
    ],
    exit_code: 7,
});
const stopped = await execute({ "main.peep": 'fn main() {\n    panic "stop";\n}\n' });
assert.equal(stopped.run.exit_code, 101);
assert.deepEqual(stopped.run.output, [{ stream: "stderr", text: "panic: stop\n  - at src/main.peep:2:5\n" }]);
const failed = await execute({ "main.peep": "fn main() {\n    let x: i32 = true;\n}\n" });
assert.match(failed.diagnostics, /\[T0001\]/);
assert.match(failed.diagnostics, /src\/main\.peep:2:18/);
assert.equal(failed.run, null);
const [badName] = await send({ files: { "peeper.toml": 'name = "my-app"\n' } });
assert.equal(badName.place.file, "peeper.toml");
// Hover and go to definition at a place, which needs no host machine.
const at = await send({
    place: { file: "src/main.peep", line: 5, column: 13 },
    files: project({
        "main.peep":
            "fn Positive<T>(const n: T) -> bool {\n    return n > 0;\n}\nfn main() {\n    println(Positive(5));\n}\n",
    }),
});
assert.match(at.hover, /fn Positive\(const n: i32 = 5\) -> bool/);
assert.deepEqual(at.definition, {
    file: "src/main.peep",
    start: { line: 1, column: 4 },
    end: { line: 1, column: 12 },
});
const complete = async (line, column) => (await send({
    place: { file: "src/main.peep", line: 6, column, ask: "completion" },
    files: project({
        "main.peep": `import "playground:other";
struct Point { x: i32 }
fn Point::shift(&self, by: i32) -> i32 { return self.x + by; }
fn main() {
    let p = Point::{ x = 1 };
${line}
}
`,
        "other.peep": "fn Value(n: i32) -> i32 { return n; }\n",
    }),
})).completion;

const member = await complete("    p.", 7);
assert.deepEqual(member.start, { line: 6, column: 7 });
assert.deepEqual(member.end, member.start);
assert.deepEqual(member.items.find(({ name }) => name === "x"), {
    name: "x", kind: "Field", detail: "x: i32", snippet: null,
});
assert.equal(member.items.find(({ name }) => name === "shift").snippet, "shift(${1:by})$0");
assert.ok(!member.items.some(({ name }) => name === "Value"));

const qualified = await complete("    other::", 12);
assert.equal(qualified.items.find(({ name }) => name === "Value").snippet, "Value(${1:n})$0");
const midword = '    println("🌱", p.shift(2));';
const start = midword.indexOf("shift") + 1;
const existingCall = await complete(midword, start + 2);
assert.deepEqual(existingCall.start, { line: 6, column: start });
assert.deepEqual(existingCall.end, { line: 6, column: start + 5 });
assert.equal(existingCall.items.find(({ name }) => name === "shift").snippet, null);
assert.equal(await complete("    // p.", 10), null);
assert.deepEqual(await send({
    files: {}, place: { file: "src/main.peep", line: 1, column: 1, ask: "completion" },
}), { completion: null });

const generic = async (typed, name) => {
    const result = await send({
        place: { file: "src/main.peep", line: 9, column: 5 + typed.length, ask: "completion" },
        files: project({ "main.peep": `struct Box<T> { value: T }
type Small = Box<u8>;
fn Keep<T>(x: T) -> T { return x; }
fn Pick<T>(x: i32) -> i32 { return x; }
fn Mixed<T, U>(x: T) -> T { return x; }
fn Box<T>::Tag() -> i32 { return 9; }
fn Box<T>::Choose<U>(x: T) -> T { return x; }
fn main() {
    ${typed};
}
fn Box<T>::New(x: T) -> Box<T> { return .{ value = x }; }
fn Box<T>::Inferred<U>(&self, x: U) -> T { return self.value; }
fn Box<T>::Explicit<U>(&self, x: i32) -> T { return self.value; }
fn Tail<T>(items: ...T) -> i32 { return 0; }
fn Const<T>(const x: T) -> T { return x; }
` }),
    });
    const item = result.completion.items.find((item) => item.name === name);
    assert.ok(item, `${typed}: no completion for ${name}`);
    return item;
};
assert.equal((await generic("Ke", "Keep")).snippet, "Keep(${1:x})$0");
assert.equal((await generic("Pi", "Pick")).snippet, "Pick::<${1:T}>(${2:x})$0");
assert.equal((await generic("Mi", "Mixed")).snippet, "Mixed::<${1:T}, ${2:U}>(${3:x})$0");
const tag = await generic("Box::Ta", "Tag");
assert.equal(tag.snippet, "::<${1:T}>::Tag()$0");
assert.equal(tag.startColumn, 8);
assert.equal(tag.filterText, "::Tag");
assert.equal((await generic("Small::Ta", "Tag")).snippet, "Tag()$0");
assert.equal((await generic("Box::<u8>::Ta", "Tag")).snippet, "Tag()$0");
assert.equal((await generic("Box::Ch", "Choose")).snippet, "::<${1:T}>::Choose::<${2:U}>(${3:x})$0");
assert.equal((await generic("Small::Ch", "Choose")).snippet, "Choose::<${1:U}>(${2:x})$0");
assert.equal((await generic("7 |> Ke", "Keep")).snippet, "Keep()$0");
assert.equal((await generic("Ta", "Tail")).snippet, "Tail::<${1:T}>()$0");
assert.equal((await generic("Co", "Const")).snippet, "Const(${1:x})$0");
assert.equal((await generic("let b = Small::New(7); b.In", "Inferred")).snippet, "Inferred(${1:x})$0");
assert.equal((await generic("let b = Small::New(7); b.Ex", "Explicit")).snippet, null);

// References, rename and tokens read the facts a compile kept.
const counted = {
    "peeper.toml": 'name = "playground"\n',
    "src/main.peep": "fn main() {\n    let count = 1;\n    let more = count + count;\n}\n",
};
const askAt = (ask, extra) => send({
    files: counted,
    place: { file: "src/main.peep", line: 2, column: 9, ask, ...extra },
});
assert.equal((await askAt("references")).references.length, 3);
assert.equal((await askAt("rename", { new_name: "total" })).rename.length, 3);
assert.match((await askAt("rename", { new_name: "more" })).refused, /a name already/);
const colored = (await send({ files: counted, tokens: "src/main.peep" })).tokens;
assert.deepEqual(colored.map((token) => token.type), ["function", "variable", "variable", "variable", "variable"]);

console.log("the wasm checker found every error, ran the programs and answered editor queries");
