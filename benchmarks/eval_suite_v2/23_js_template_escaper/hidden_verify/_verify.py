import shutil, subprocess, sys

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

script = 'import assert from "node:assert/strict";\nimport { renderTemplate } from "./src/template.mjs";\n\nconst out = renderTemplate(\n  "Hi {{user.name}}, role={{user.role|guest}}, bio={{user.bio}}, proto={{__proto__.x|safe}}",\n  { user: { name: "Ada", bio: "<script>alert(\'x&y\')</script>" } }\n);\nassert.equal(out, "Hi Ada, role=guest, bio=&lt;script&gt;alert(&#39;x&amp;y&#39;)&lt;/script&gt;, proto=safe");\nconsole.log("OK");\n'
res = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, encoding="utf-8", errors="replace")
print(res.stdout)
if res.returncode != 0:
    print(res.stderr, file=sys.stderr)
    sys.exit(res.returncode)
