#!/usr/bin/env python3
"""Times the bundled compiler on generated programs of 1,000-line modules, so
every step of the editor-first work is measured the same way
(docs/editor-first-design.md, section 7). For each module count given, writes
target/scale/p<count> if it is missing, then times `peeper check` and an
editor session on the module in the middle: opening it (a full check), the
same text again, a body edit, and a new function, which other modules see.
The server answers messages in order, so a hover sent after a change answers
once the check of that change is done. Build the bundle first
(scripts/build.sh).

    scripts/scale.py 200 1000
"""

import json
import os
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PEEPER = os.path.join(ROOT, "build", "bin", "peeper")


def module(k):
    """The text of module `k`: it imports the one before it and one further
    back, declares a struct with a method, and each of its 100 functions
    calls into an import."""
    lines = []
    imports = sorted({k - 1, k // 2} - {k}) if k > 0 else []
    for i in imports:
        lines.append(f'import "scale:m{i:04}";')
    lines.append("")
    lines.append("struct Point { x: i32, y: i32 }")
    lines.append("")
    lines.append("fn Point::Sum(&self) -> i32 {")
    lines.append("    return self.x + self.y;")
    lines.append("}")
    for n in range(100):
        lines.append("")
        lines.append(f"fn F{n}(a: i32) -> i32 {{")
        lines.append(f"    let p = Point::{{ x = a, y = a + {n} }};")
        lines.append("    let mut total = p.Sum();")
        lines.append("    for i in 0..3 {")
        lines.append("        total = total + i;")
        lines.append("    }")
        if imports:
            lines.append(f"    total = total + m{imports[-1]:04}::F{n}(a);")
        lines.append("    return total;")
        lines.append("}")
    return "\n".join(lines) + "\n"


def generate(modules, folder):
    """Writes the project of `modules` modules and a `main` into `folder`."""
    os.makedirs(f"{folder}/src", exist_ok=True)
    with open(f"{folder}/peeper.toml", "w") as f:
        f.write('name = "scale"\nbuild = "program"\n')
    for k in range(modules):
        with open(f"{folder}/src/m{k:04}.peep", "w") as f:
            f.write(module(k))
    last = f"m{modules - 1:04}"
    with open(f"{folder}/src/main.peep", "w") as f:
        f.write(f'import "scale:{last}";\n\nfn main() {{\n    println({last}::F0(1));\n}}\n')


class Server:
    """A `peeper lsp` spoken to over its standard input and output."""

    def __init__(self):
        self.process = subprocess.Popen([PEEPER, "lsp"], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE)
        self.last_id = 0

    def send(self, message):
        body = json.dumps(message).encode()
        self.process.stdin.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
        self.process.stdin.flush()

    def receive(self):
        length = 0
        while True:
            line = self.process.stdout.readline().strip()
            if not line:
                break
            if line.startswith(b"Content-Length:"):
                length = int(line.split(b":")[1])
        return json.loads(self.process.stdout.read(length))

    def request(self, method, params):
        self.last_id += 1
        self.send({"jsonrpc": "2.0", "id": self.last_id, "method": method, "params": params})
        while True:
            message = self.receive()
            if message.get("id") == self.last_id:
                return message

    def notify(self, method, params):
        self.send({"jsonrpc": "2.0", "method": method, "params": params})


def time_editor(folder):
    """Prints the time of each editor step on the middle module of `folder`."""
    server = Server()
    server.request("initialize", {"processId": None, "rootUri": None, "capabilities": {}})
    server.notify("initialized", {})
    files = sorted(os.listdir(f"{folder}/src"))
    middle = f"{folder}/src/{files[len(files) // 2]}"
    uri = "file://" + middle
    text = open(middle).read()
    place = {"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}
    version = [1]

    def timed(label, change):
        start = time.perf_counter()
        change()
        server.request("textDocument/hover", place)
        print(f"editor, {label}: {(time.perf_counter() - start) * 1000:.0f} ms")

    def edit(new_text):
        version[0] += 1
        document = {"uri": uri, "version": version[0]}
        server.notify("textDocument/didChange",
                      {"textDocument": document, "contentChanges": [{"text": new_text}]})
        server.notify("textDocument/didSave", {"textDocument": {"uri": uri}})

    opened = {"uri": uri, "languageId": "peeper", "version": 1, "text": text}
    timed("open (full check)", lambda: server.notify("textDocument/didOpen",
                                                     {"textDocument": opened}))
    timed("nothing changed", lambda: edit(text))
    timed("body edit", lambda: edit(text.replace("for i in 0..3", "for i in 0..4", 1)))
    timed("body edit back", lambda: edit(text))
    timed("add one function", lambda: edit(text + "\nfn Added() -> i32 {\n    return 1;\n}\n"))
    timed("that edit back", lambda: edit(text))
    server.process.kill()


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    for count in map(int, sys.argv[1:]):
        folder = os.path.join(ROOT, "target", "scale", f"p{count}")
        if not os.path.exists(f"{folder}/src/main.peep"):
            generate(count, folder)
        print(f"== {count} modules")
        start = time.perf_counter()
        subprocess.run([PEEPER, "check", folder], check=True, stdout=subprocess.DEVNULL)
        print(f"peeper check: {time.perf_counter() - start:.2f} s")
        time_editor(folder)


main()
