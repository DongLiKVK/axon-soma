(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { el, showToast } = UI;

  const SVG_NS = "http://www.w3.org/2000/svg";
  const MAX_HIGHLIGHT_CHARS = 24000;

  const LATEX_SYMBOLS = {
    alpha: "α",
    beta: "β",
    gamma: "γ",
    delta: "δ",
    epsilon: "ε",
    varepsilon: "ε",
    zeta: "ζ",
    eta: "η",
    theta: "θ",
    vartheta: "ϑ",
    iota: "ι",
    kappa: "κ",
    lambda: "λ",
    mu: "μ",
    nu: "ν",
    xi: "ξ",
    pi: "π",
    rho: "ρ",
    sigma: "σ",
    tau: "τ",
    upsilon: "υ",
    phi: "φ",
    varphi: "φ",
    chi: "χ",
    psi: "ψ",
    omega: "ω",
    Gamma: "Γ",
    Delta: "Δ",
    Theta: "Θ",
    Lambda: "Λ",
    Xi: "Ξ",
    Pi: "Π",
    Sigma: "Σ",
    Upsilon: "Υ",
    Phi: "Φ",
    Psi: "Ψ",
    Omega: "Ω",
    sum: "∑",
    prod: "∏",
    int: "∫",
    oint: "∮",
    infty: "∞",
    pm: "±",
    mp: "∓",
    times: "×",
    cdot: "·",
    div: "÷",
    le: "≤",
    leq: "≤",
    ge: "≥",
    geq: "≥",
    neq: "≠",
    ne: "≠",
    approx: "≈",
    equiv: "≡",
    sim: "∼",
    propto: "∝",
    to: "→",
    rightarrow: "→",
    leftarrow: "←",
    leftrightarrow: "↔",
    Rightarrow: "⇒",
    Leftarrow: "⇐",
    Leftrightarrow: "⇔",
    mapsto: "↦",
    in: "∈",
    notin: "∉",
    ni: "∋",
    subset: "⊂",
    subseteq: "⊆",
    supset: "⊃",
    supseteq: "⊇",
    cup: "∪",
    cap: "∩",
    setminus: "∖",
    emptyset: "∅",
    varnothing: "∅",
    forall: "∀",
    exists: "∃",
    nexists: "∄",
    neg: "¬",
    land: "∧",
    lor: "∨",
    nabla: "∇",
    partial: "∂",
    ldots: "…",
    cdots: "⋯",
    vdots: "⋮",
    ddots: "⋱",
    degree: "°",
    perp: "⊥",
    parallel: "∥",
    angle: "∠",
    triangle: "△",
  };

  const LANG_KEYWORDS = {
    rust: new Set([
      "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
      "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
      "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super",
      "trait", "true", "type", "unsafe", "use", "where", "while", "macro_rules",
    ]),
    js: new Set([
      "async", "await", "break", "case", "catch", "class", "const", "continue", "debugger",
      "default", "delete", "do", "else", "export", "extends", "false", "finally", "for",
      "from", "function", "if", "import", "in", "instanceof", "let", "new", "null", "of",
      "return", "static", "super", "switch", "this", "throw", "true", "try", "typeof",
      "undefined", "var", "void", "while", "with", "yield", "interface", "type", "enum",
      "implements", "private", "public", "protected", "readonly", "as",
    ]),
    python: new Set([
      "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
      "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import",
      "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return",
      "True", "try", "while", "with", "yield", "match", "case",
    ]),
    bash: new Set([
      "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case",
      "esac", "in", "function", "select", "return", "exit", "export", "local", "readonly",
      "source", "true", "false", "param", "try", "catch", "finally", "foreach",
    ]),
    sql: new Set([
      "select", "from", "where", "and", "or", "not", "in", "is", "null", "as", "join",
      "inner", "left", "right", "full", "outer", "on", "group", "by", "having", "order",
      "asc", "desc", "limit", "offset", "insert", "into", "values", "update", "set",
      "delete", "create", "table", "index", "view", "drop", "alter", "primary", "key",
      "foreign", "references", "distinct", "union", "all", "case", "when", "then", "else",
      "end", "with", "exists", "between", "like", "true", "false",
    ]),
    go: new Set([
      "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough",
      "for", "func", "go", "goto", "if", "import", "interface", "map", "package", "range",
      "return", "select", "struct", "switch", "type", "var", "true", "false", "nil",
    ]),
    c: new Set([
      "auto", "break", "case", "char", "const", "continue", "default", "do", "double", "else",
      "enum", "extern", "float", "for", "goto", "if", "inline", "int", "long", "register",
      "return", "short", "signed", "sizeof", "static", "struct", "switch", "typedef", "union",
      "unsigned", "void", "volatile", "while", "class", "namespace", "template", "typename",
      "public", "private", "protected", "virtual", "override", "nullptr", "true", "false",
      "new", "delete", "using", "include", "define", "ifdef", "endif",
    ]),
  };

  function normalizeLangFamily(lang) {
    const l = String(lang || "").trim().toLowerCase();
    if (l === "rust" || l === "rs") return "rust";
    if (["js", "javascript", "mjs", "cjs", "ts", "typescript", "jsx", "tsx"].includes(l)) return "js";
    if (l === "python" || l === "py") return "python";
    if (l === "json" || l === "jsonc") return "json";
    if (["bash", "sh", "shell", "zsh", "pwsh", "powershell", "ps1"].includes(l)) return "bash";
    if (l === "css" || l === "scss" || l === "less") return "css";
    if (l === "html" || l === "xml" || l === "svg") return "html";
    if (l === "sql") return "sql";
    if (l === "yaml" || l === "yml") return "yaml";
    if (l === "toml" || l === "ini") return "toml";
    if (l === "go" || l === "golang") return "go";
    if (["c", "cpp", "cc", "cxx", "h", "hpp"].includes(l)) return "c";
    return "";
  }

  function safeLinkHref(raw) {
    const s = String(raw || "").trim();
    if (!s) return null;
    if (/^https?:\/\/\S+$/i.test(s)) return s;
    if (s.startsWith("#") || (s.startsWith("/") && !s.startsWith("//"))) return s;
    return null;
  }

  function readBraceGroup(str, startIdx) {
    if (startIdx >= str.length) return { content: "", next: startIdx };
    if (str[startIdx] !== "{") {
      if (str[startIdx] === "\\") {
        let j = startIdx + 1;
        while (j < str.length && /[a-zA-Z]/.test(str[j])) j += 1;
        if (j === startIdx + 1 && j < str.length) j += 1;
        return { content: str.slice(startIdx, j), next: j };
      }
      return { content: str[startIdx], next: startIdx + 1 };
    }
    let depth = 0;
    let i = startIdx;
    while (i < str.length) {
      if (str[i] === "\\") {
        i += 2;
        continue;
      }
      if (str[i] === "{") depth += 1;
      else if (str[i] === "}") {
        depth -= 1;
        if (depth === 0) {
          return { content: str.slice(startIdx + 1, i), next: i + 1 };
        }
      }
      i += 1;
    }
    return { content: str.slice(startIdx + 1), next: str.length };
  }

  function appendMathExpr(target, expr) {
    const s = String(expr || "");
    let i = 0;
    while (i < s.length) {
      const ch = s[i];
      if (ch === "\\") {
        let j = i + 1;
        while (j < s.length && /[a-zA-Z]/.test(s[j])) j += 1;
        if (j === i + 1 && j < s.length) {
          target.appendChild(document.createTextNode(s[j]));
          i = j + 1;
          continue;
        }
        const cmd = s.slice(i + 1, j);
        i = j;
        if (cmd === "frac" || cmd === "dfrac" || cmd === "tfrac") {
          while (i < s.length && s[i] === " ") i += 1;
          const num = readBraceGroup(s, i);
          i = num.next;
          while (i < s.length && s[i] === " ") i += 1;
          const den = readBraceGroup(s, i);
          i = den.next;
          const numNode = el("span", { className: "math-num md-math-num" });
          const denNode = el("span", { className: "math-den md-math-den" });
          appendMathExpr(numNode, num.content);
          appendMathExpr(denNode, den.content);
          target.appendChild(el("span", { className: "math-frac md-math-frac" }, [numNode, denNode]));
        } else if (cmd === "sqrt") {
          while (i < s.length && s[i] === " ") i += 1;
          let rootIdxNode = null;
          if (s[i] === "[") {
            const closeBracket = s.indexOf("]", i + 1);
            if (closeBracket !== -1) {
              const idxContent = s.slice(i + 1, closeBracket);
              rootIdxNode = document.createElement("sup");
              rootIdxNode.className = "md-math-root-index";
              appendMathExpr(rootIdxNode, idxContent);
              i = closeBracket + 1;
              while (i < s.length && s[i] === " ") i += 1;
            }
          }
          const rad = readBraceGroup(s, i);
          i = rad.next;
          const radNode = el("span", { className: "math-radicand md-math-radicand" });
          appendMathExpr(radNode, rad.content);
          target.appendChild(
            el("span", { className: "math-sqrt md-math-sqrt" }, [
              rootIdxNode,
              document.createTextNode("√"),
              radNode,
            ])
          );
        } else if (cmd === "text" || cmd === "mathrm" || cmd === "mathbf" || cmd === "operatorname") {
          while (i < s.length && s[i] === " ") i += 1;
          const grp = readBraceGroup(s, i);
          i = grp.next;
          const cls = cmd === "mathbf" ? "math-bold" : "math-text";
          target.appendChild(el("span", { className: cls, text: grp.content }));
        } else if (Object.prototype.hasOwnProperty.call(LATEX_SYMBOLS, cmd)) {
          target.appendChild(document.createTextNode(LATEX_SYMBOLS[cmd]));
        } else if (cmd === "left" || cmd === "right") {
          // Skip sizing modifiers.
        } else {
          target.appendChild(document.createTextNode(cmd));
        }
      } else if (ch === "^" || ch === "_") {
        const grp = readBraceGroup(s, i + 1);
        i = grp.next;
        const scriptEl = document.createElement(ch === "^" ? "sup" : "sub");
        appendMathExpr(scriptEl, grp.content);
        target.appendChild(scriptEl);
      } else if (ch === "{") {
        const grp = readBraceGroup(s, i);
        i = grp.next;
        appendMathExpr(target, grp.content);
      } else {
        target.appendChild(document.createTextNode(ch));
        i += 1;
      }
    }
  }

  function buildMathNode(expr, displayMode) {
    const cls = displayMode ? "math-block" : "math-inline";
    const node = el(displayMode ? "div" : "span", {
      className: cls,
      "aria-label": String(expr || "").trim(),
      title: String(expr || "").trim(),
    });
    appendMathExpr(node, String(expr || "").trim());
    return node;
  }

  const KNOWN_ROOT_FILES = new Set([
    "cargo.toml",
    "cargo.lock",
    "readme.md",
    "agents.md",
    "gemini.md",
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "tsconfig.json",
    "makefile",
    "dockerfile",
    "license",
  ]);

  function extractWorkspaceFileRef(codeText) {
    let raw = String(codeText || "").trim();
    if (!raw || raw.length > 220) return null;
    if (/\s/.test(raw) || raw.includes("://") || raw.includes("..") || raw.startsWith("-") || raw.startsWith("/")) {
      return null;
    }
    raw = raw.replace(/^@+/, "").replace(/^\.\//, "").replace(/\\/g, "/");
    let line = 0;
    const hashMatch = /#L(\d+)(?:-L?\d+)?(?:C\d+)?$/i.exec(raw);
    if (hashMatch) {
      line = Number(hashMatch[1]) || 0;
      raw = raw.slice(0, hashMatch.index);
    } else {
      const colonMatch = /:(\d+)(?::\d+|-\d+)?$/.exec(raw);
      if (colonMatch) {
        line = Number(colonMatch[1]) || 0;
        raw = raw.slice(0, colonMatch.index);
      }
    }
    if (!raw || raw.startsWith("/") || raw.endsWith("/") || raw.includes("..")) return null;
    if (/^[a-zA-Z]:/.test(raw)) return null;
    if (!/^[a-zA-Z0-9_.\-/]+$/.test(raw)) return null;
    const hasSlash = raw.includes("/");
    const base = hasSlash ? raw.split("/").pop() : raw;
    if (!base) return null;
    const isKnownRoot = KNOWN_ROOT_FILES.has(base.toLowerCase());
    const hasExt = /\.[a-zA-Z0-9]{1,8}$/.test(base);
    if (!hasSlash && !isKnownRoot) return null;
    if (hasSlash && !hasExt && !isKnownRoot) return null;
    return { path: raw, line };
  }

  function makeChatLink(label, href) {
    const isHttp = href.startsWith("http");
    const isLoopback =
      isHttp &&
      typeof UI.isLoopbackPreviewUrl === "function" &&
      UI.isLoopbackPreviewUrl(href);
    const a = el("a", {
      className: "rich-link",
      text: label,
      href,
      target: isHttp ? "_blank" : null,
      rel: isHttp ? "noopener noreferrer" : null,
      title: isLoopback ? "点击在右侧浏览器预览（Ctrl+点击外部打开）" : null,
    });
    if (isHttp) {
      a.addEventListener("click", (e) => {
        if (
          typeof UI.isLoopbackPreviewUrl === "function" &&
          UI.isLoopbackPreviewUrl(href) &&
          typeof UI.openUrlInCompanion === "function" &&
          !e.ctrlKey &&
          !e.metaKey &&
          !e.shiftKey &&
          e.button === 0
        ) {
          e.preventDefault();
          UI.openUrlInCompanion(href);
        }
      });
    }
    return a;
  }

  function buildFileLinkButton(label, ref, extraClass) {
    const cls = extraClass ? `${extraClass} md-file-link` : "md-file-link";
    const attrs = {
      type: "button",
      className: cls,
      text: label,
      "data-file-path": ref.path,
      "data-line": ref.line > 0 ? String(ref.line) : "",
      title: ref.line > 0 ? `打开 ${ref.path} 第 ${ref.line} 行` : `打开 ${ref.path}`,
    };
    const btn = el("button", attrs);
    btn.addEventListener("click", () => {
      if (typeof UI.openFileInCompanion === "function") {
        UI.openFileInCompanion(ref.path, { line: ref.line });
      } else {
        const copyTarget = ref.line > 0 ? `${ref.path}:${ref.line}` : ref.path;
        copyCardText(copyTarget, null, "", `已复制路径: ${copyTarget}`);
      }
    });
    return btn;
  }

  function appendPlainTextWithFileLinks(target, text) {
    const seg = String(text || "");
    if (!seg) return;
    const fileRefRe =
      /(?:\.\/)?[a-zA-Z0-9_.-]+(?:\/[a-zA-Z0-9_.-]+)*\.[a-zA-Z0-9]{1,8}(?::\d+(?:[:-]\d+)?|#L\d+(?:-L?\d+)?(?:C\d+)?)/gi;
    let last = 0;
    let fm;
    while ((fm = fileRefRe.exec(seg)) !== null) {
      const candidate = fm[0];
      const before = fm.index > 0 ? seg[fm.index - 1] : "";
      const beforeTwo = fm.index >= 2 ? seg.slice(fm.index - 2, fm.index) : "";
      const beforeThree = fm.index >= 3 ? seg.slice(fm.index - 3, fm.index) : "";
      if (
        beforeThree === "://" ||
        beforeTwo === "//" ||
        (before && /[a-zA-Z0-9_./:@-]/.test(before))
      ) {
        continue;
      }
      const ref = extractWorkspaceFileRef(candidate);
      if (!ref) continue;
      if (fm.index > last) {
        target.appendChild(document.createTextNode(seg.slice(last, fm.index)));
      }
      target.appendChild(buildFileLinkButton(candidate, ref, ""));
      last = fileRefRe.lastIndex;
    }
    if (last < seg.length) {
      target.appendChild(document.createTextNode(seg.slice(last)));
    }
  }

  function appendInlineRich(target, text) {
    const raw = String(text || "");
    const pattern =
      /(`[^`]+`|\[[^\]]+\]\([^)\s]+\)|\*\*(?!\s+\*\*)(?:[^*]|\*(?!\*))+?\*\*|~~[^~]+~~|\*[^*\s][^*]*\*|\$[^$\s](?:[^$]*[^$\s])?\$|https?:\/\/[^\s<>()]+[^\s<>().,;:!?'"])/g;
    let lastIdx = 0;
    let m;
    while ((m = pattern.exec(raw)) !== null) {
      const token = m[0];
      if (token.startsWith("$") && token.endsWith("$")) {
        const nextChar = raw[pattern.lastIndex] || "";
        const prevChar = m.index > 0 ? raw[m.index - 1] : "";
        if (/\d/.test(nextChar) || /\d/.test(prevChar)) {
          continue;
        }
      }
      if (m.index > lastIdx) {
        appendPlainTextWithFileLinks(target, raw.slice(lastIdx, m.index));
      }
      if (token.startsWith("`")) {
        const inner = token.slice(1, -1);
        const ref = extractWorkspaceFileRef(inner);
        if (ref) {
          target.appendChild(buildFileLinkButton(inner, ref, "rich-inline-code rich-file-link"));
        } else {
          target.appendChild(el("code", { className: "rich-inline-code", text: inner }));
        }
      } else if (token.startsWith("[")) {
        const lm = /^\[([^\]]+)\]\(([^)\s]+)\)$/.exec(token);
        const href = lm ? safeLinkHref(lm[2]) : null;
        if (lm && href) {
          target.appendChild(makeChatLink(lm[1], href));
        } else {
          target.appendChild(document.createTextNode(token));
        }
      } else if (token.startsWith("**")) {
        const strong = el("strong");
        appendInlineRich(strong, token.slice(2, -2));
        target.appendChild(strong);
      } else if (token.startsWith("~~")) {
        const del = el("del", { className: "rich-del" });
        appendInlineRich(del, token.slice(2, -2));
        target.appendChild(del);
      } else if (token.startsWith("*")) {
        const em = el("em");
        appendInlineRich(em, token.slice(1, -1));
        target.appendChild(em);
      } else if (token.startsWith("$") && token.endsWith("$")) {
        target.appendChild(buildMathNode(token.slice(1, -1), false));
      } else if (token.startsWith("http://") || token.startsWith("https://")) {
        target.appendChild(makeChatLink(token, token));
      } else {
        target.appendChild(document.createTextNode(token));
      }
      lastIdx = pattern.lastIndex;
    }
    if (lastIdx < raw.length) {
      appendPlainTextWithFileLinks(target, raw.slice(lastIdx));
    }
  }

  function flashCopyButton(btn, originalLabel) {
    if (!btn) return;
    btn.textContent = "✓ 已复制";
    btn.classList.add("is-copied");
    clearTimeout(btn._copyResetTimer);
    btn._copyResetTimer = setTimeout(() => {
      btn.textContent = originalLabel;
      btn.classList.remove("is-copied");
    }, 1600);
  }

  async function copyCardText(text, btn, originalLabel, toastMsg) {
    const ok =
      typeof UI.copyTextWithFallback === "function"
        ? await UI.copyTextWithFallback(text)
        : navigator.clipboard && typeof navigator.clipboard.writeText === "function"
          ? await navigator.clipboard.writeText(text).then(() => true).catch(() => false)
          : false;
    if (ok) {
      if (btn) flashCopyButton(btn, originalLabel);
      if (toastMsg && typeof showToast === "function") showToast(toastMsg);
    } else if (typeof showToast === "function") {
      showToast("复制失败", true);
    }
  }

  function emitToken(parent, cls, text) {
    if (!text) return;
    if (!cls) {
      parent.appendChild(document.createTextNode(text));
    } else {
      parent.appendChild(el("span", { className: cls, text }));
    }
  }

  function appendHighlightedCode(pre, lang, codeText) {
    const text = String(codeText || "");
    const family = normalizeLangFamily(lang);
    if (!family || text.length > MAX_HIGHLIGHT_CHARS) {
      pre.textContent = text;
      return;
    }

    const keywords = LANG_KEYWORDS[family] || null;
    const isCaseInsensitiveKw = family === "sql";
    const supportsHashComment = ["python", "bash", "yaml", "toml"].includes(family);
    const supportsSlashComment = ["rust", "js", "go", "c", "css"].includes(family);
    const supportsSqlComment = family === "sql";

    const frag = document.createDocumentFragment();
    let i = 0;
    const n = text.length;

    while (i < n) {
      const ch = text[i];
      const next = text[i + 1] || "";

      // HTML / XML tags and comments
      if (family === "html" && ch === "<") {
        if (text.startsWith("<!--", i)) {
          const end = text.indexOf("-->", i + 4);
          const stop = end === -1 ? n : end + 3;
          emitToken(frag, "tok-com", text.slice(i, stop));
          i = stop;
          continue;
        }
        const close = text.indexOf(">", i + 1);
        if (close !== -1 && close - i < 200) {
          emitToken(frag, "tok-kw", text.slice(i, close + 1));
          i = close + 1;
          continue;
        }
      }

      // Line comments
      if (supportsSlashComment && ch === "/" && next === "/") {
        const end = text.indexOf("\n", i);
        const stop = end === -1 ? n : end;
        emitToken(frag, "tok-com", text.slice(i, stop));
        i = stop;
        continue;
      }
      if (supportsSlashComment && ch === "/" && next === "*") {
        const end = text.indexOf("*/", i + 2);
        const stop = end === -1 ? n : end + 2;
        emitToken(frag, "tok-com", text.slice(i, stop));
        i = stop;
        continue;
      }
      if (supportsSqlComment && ch === "-" && next === "-") {
        const end = text.indexOf("\n", i);
        const stop = end === -1 ? n : end;
        emitToken(frag, "tok-com", text.slice(i, stop));
        i = stop;
        continue;
      }
      if (supportsHashComment && ch === "#") {
        const end = text.indexOf("\n", i);
        const stop = end === -1 ? n : end;
        emitToken(frag, "tok-com", text.slice(i, stop));
        i = stop;
        continue;
      }

      // Strings
      if (ch === '"' || ch === "'" || (ch === "`" && (family === "js" || family === "bash"))) {
        let j = i + 1;
        while (j < n) {
          if (text[j] === "\\" && family !== "sql") {
            j += 2;
            continue;
          }
          if (text[j] === ch) {
            j += 1;
            break;
          }
          if (text[j] === "\n" && ch !== "`") break;
          j += 1;
        }
        const slice = text.slice(i, j);
        // Detect JSON / YAML / CSS object keys
        let k = j;
        while (k < n && (text[k] === " " || text[k] === "\t")) k += 1;
        const isKey = (family === "json" || family === "yaml") && text[k] === ":";
        emitToken(frag, isKey ? "tok-key" : "tok-str", slice);
        i = j;
        continue;
      }

      // Numbers
      if (/\d/.test(ch) && (i === 0 || !/[a-zA-Z0-9_]/.test(text[i - 1]))) {
        let j = i + 1;
        while (j < n && /[0-9a-fA-FxXoObB._]/.test(text[j])) j += 1;
        emitToken(frag, "tok-num", text.slice(i, j));
        i = j;
        continue;
      }

      // Identifiers, keywords, types, functions, YAML/TOML/CSS keys
      if (/[a-zA-Z_$]/.test(ch)) {
        let j = i + 1;
        while (j < n && /[a-zA-Z0-9_$-]/.test(text[j])) {
          if (text[j] === "-" && family !== "css" && family !== "yaml") break;
          j += 1;
        }
        const word = text.slice(i, j);
        const lookup = isCaseInsensitiveKw ? word.toLowerCase() : word;
        let k = j;
        while (k < n && (text[k] === " " || text[k] === "\t")) k += 1;
        if (keywords && keywords.has(lookup)) {
          emitToken(frag, "tok-kw", word);
        } else if (family === "json" && (word === "true" || word === "false" || word === "null")) {
          emitToken(frag, "tok-kw", word);
        } else if ((family === "yaml" || family === "toml" || family === "css") && text[k] === ":") {
          emitToken(frag, "tok-key", word);
        } else if (family === "toml" && text[k] === "=") {
          emitToken(frag, "tok-key", word);
        } else if (/^[A-Z][a-zA-Z0-9_]+$/.test(word) && family !== "sql") {
          emitToken(frag, "tok-type", word);
        } else if (text[k] === "(" && family !== "yaml" && family !== "toml") {
          emitToken(frag, "tok-fn", word);
        } else {
          emitToken(frag, "", word);
        }
        i = j;
        continue;
      }

      // Plain punctuation / whitespace run
      let j = i + 1;
      while (j < n && !/[a-zA-Z0-9_$"'`/<#-]/.test(text[j])) j += 1;
      emitToken(frag, "", text.slice(i, j));
      i = j;
    }

    pre.replaceChildren(frag);
  }

  function svgEl(tag, attrs, children) {
    const node = document.createElementNS(SVG_NS, tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v !== null && v !== undefined) node.setAttribute(k, String(v));
      }
    }
    if (children) {
      for (const child of children) {
        if (child) node.appendChild(child);
      }
    }
    return node;
  }

  function parseMermaidFlowchart(codeText) {
    const lines = codeText.split("\n").map((l) => l.trim()).filter((l) => l && !l.startsWith("%%"));
    if (!lines.length) return null;
    const headMatch = /^(?:flowchart|graph)\s+(TD|TB|LR|RL|BT)?/i.exec(lines[0]);
    if (!headMatch) return null;
    const dir = (headMatch[1] || "TD").toUpperCase();
    const isHoriz = dir === "LR" || dir === "RL";

    const nodes = new Map();
    const edges = [];

    const ensureNode = (rawToken) => {
      const token = String(rawToken || "").trim();
      if (!token) return null;
      let m = /^([a-zA-Z0-9_.-]+)\s*\(\(([\s\S]*?)\)\)$/.exec(token);
      let id = token;
      let label = null;
      let shape = "rect";
      if (m) {
        id = m[1];
        label = m[2].replace(/^"|"$/g, "");
        shape = "circle";
      } else if ((m = /^([a-zA-Z0-9_.-]+)\s*\{([\s\S]*?)\}$/.exec(token))) {
        id = m[1];
        label = m[2].replace(/^"|"$/g, "");
        shape = "diamond";
      } else if ((m = /^([a-zA-Z0-9_.-]+)\s*\(([\s\S]*?)\)$/.exec(token))) {
        id = m[1];
        label = m[2].replace(/^"|"$/g, "");
        shape = "round";
      } else if ((m = /^([a-zA-Z0-9_.-]+)\s*\[([\s\S]*?)\]$/.exec(token))) {
        id = m[1];
        label = m[2].replace(/^"|"$/g, "");
        shape = "rect";
      } else if ((m = /^([a-zA-Z0-9_.-]+)$/.exec(token))) {
        id = m[1];
      } else {
        return null;
      }
      if (!nodes.has(id)) {
        nodes.set(id, { id, label: label || id, shape });
      } else if (label) {
        const existing = nodes.get(id);
        existing.label = label;
        existing.shape = shape;
      }
      return id;
    };

    const edgeRegex = /(-->|-.->|==>|--|---)(?:\|([^|]*)\|)?/;
    for (let i = 1; i < lines.length; i += 1) {
      const line = lines[i].replace(/;$/, "");
      if (/^(?:subgraph|end|classDef|class|style|linkStyle)\b/i.test(line)) continue;
      const em = edgeRegex.exec(line);
      if (em) {
        const left = line.slice(0, em.index).trim();
        const right = line.slice(em.index + em[0].length).trim();
        const fromId = ensureNode(left);
        const toId = ensureNode(right);
        if (fromId && toId) {
          edges.push({
            from: fromId,
            to: toId,
            label: em[2] ? em[2].trim() : "",
            dashed: em[1] === "-.->",
            thick: em[1] === "==>",
          });
        }
      } else {
        ensureNode(line);
      }
    }

    if (!nodes.size) return null;

    // Assign topological layers via BFS.
    const indeg = new Map();
    const adj = new Map();
    for (const id of nodes.keys()) {
      indeg.set(id, 0);
      adj.set(id, []);
    }
    for (const e of edges) {
      if (adj.has(e.from) && indeg.has(e.to)) {
        adj.get(e.from).push(e.to);
        indeg.set(e.to, indeg.get(e.to) + 1);
      }
    }
    const layer = new Map();
    const queue = [];
    for (const [id, d] of indeg.entries()) {
      if (d === 0) {
        layer.set(id, 0);
        queue.push(id);
      }
    }
    if (!queue.length) {
      const firstId = nodes.keys().next().value;
      layer.set(firstId, 0);
      queue.push(firstId);
    }
    const seen = new Set();
    while (queue.length) {
      const u = queue.shift();
      if (seen.has(u)) continue;
      seen.add(u);
      const nextLayer = (layer.get(u) || 0) + 1;
      for (const v of adj.get(u) || []) {
        if (!layer.has(v) || layer.get(v) < nextLayer) {
          if (nextLayer <= nodes.size) layer.set(v, nextLayer);
        }
        if (!seen.has(v)) queue.push(v);
      }
    }
    for (const id of nodes.keys()) {
      if (!layer.has(id)) layer.set(id, 0);
    }

    const groups = new Map();
    let maxLayer = 0;
    for (const [id, l] of layer.entries()) {
      if (!groups.has(l)) groups.set(l, []);
      groups.get(l).push(id);
      if (l > maxLayer) maxLayer = l;
    }

    const nodeW = 148;
    const nodeH = 44;
    const gapX = isHoriz ? 72 : 34;
    const gapY = isHoriz ? 30 : 54;
    const pad = 24;

    const coords = new Map();
    let maxRows = 1;
    for (const list of groups.values()) {
      if (list.length > maxRows) maxRows = list.length;
    }

    const totalLayers = maxLayer + 1;
    const width = isHoriz
      ? pad * 2 + totalLayers * nodeW + Math.max(0, totalLayers - 1) * gapX
      : pad * 2 + maxRows * nodeW + Math.max(0, maxRows - 1) * gapX;
    const height = isHoriz
      ? pad * 2 + maxRows * nodeH + Math.max(0, maxRows - 1) * gapY
      : pad * 2 + totalLayers * nodeH + Math.max(0, totalLayers - 1) * gapY;

    for (const [l, list] of groups.entries()) {
      const span = list.length;
      const effLayer = dir === "RL" || dir === "BT" ? maxLayer - l : l;
      list.forEach((id, idx) => {
        if (isHoriz) {
          const colH = span * nodeH + Math.max(0, span - 1) * gapY;
          const startY = (height - colH) / 2;
          coords.set(id, {
            x: pad + effLayer * (nodeW + gapX),
            y: startY + idx * (nodeH + gapY),
            w: nodeW,
            h: nodeH,
          });
        } else {
          const rowW = span * nodeW + Math.max(0, span - 1) * gapX;
          const startX = (width - rowW) / 2;
          coords.set(id, {
            x: startX + idx * (nodeW + gapX),
            y: pad + effLayer * (nodeH + gapY),
            w: nodeW,
            h: nodeH,
          });
        }
      });
    }

    const markerId = `soma-arrow-${Math.random().toString(36).slice(2, 8)}`;
    const defs = svgEl("defs", {}, [
      svgEl(
        "marker",
        {
          id: markerId,
          viewBox: "0 0 10 10",
          refX: 8.5,
          refY: 5,
          markerWidth: 6,
          markerHeight: 6,
          orient: "auto-start-reverse",
        },
        [svgEl("path", { d: "M 0 1 L 10 5 L 0 9 z", class: "mermaid-arrow" })]
      ),
    ]);

    const svgChildren = [defs];

    for (const e of edges) {
      const a = coords.get(e.from);
      const b = coords.get(e.to);
      if (!a || !b) continue;
      let x1 = a.x + a.w / 2;
      let y1 = a.y + a.h;
      let x2 = b.x + b.w / 2;
      let y2 = b.y;
      if (isHoriz) {
        x1 = a.x + a.w;
        y1 = a.y + a.h / 2;
        x2 = b.x;
        y2 = b.y + b.h / 2;
        if (b.x < a.x) {
          x1 = a.x;
          x2 = b.x + b.w;
        }
      } else if (b.y < a.y) {
        y1 = a.y;
        y2 = b.y + b.h;
      }
      const lineAttrs = {
        x1,
        y1,
        x2,
        y2,
        class: `mermaid-edge${e.thick ? " is-thick" : ""}`,
        "marker-end": `url(#${markerId})`,
      };
      if (e.dashed) lineAttrs["stroke-dasharray"] = "5 4";
      svgChildren.push(svgEl("line", lineAttrs));
      if (e.label) {
        const lx = (x1 + x2) / 2;
        const ly = (y1 + y2) / 2 - 4;
        const t = svgEl("text", { x: lx, y: ly, class: "mermaid-edge-label", "text-anchor": "middle" });
        t.textContent = e.label.slice(0, 20);
        svgChildren.push(t);
      }
    }

    for (const [id, info] of nodes.entries()) {
      const c = coords.get(id);
      if (!c) continue;
      const cx = c.x + c.w / 2;
      const cy = c.y + c.h / 2;
      let shapeEl;
      if (info.shape === "diamond") {
        const pts = `${cx},${c.y - 4} ${c.x + c.w},${cy} ${cx},${c.y + c.h + 4} ${c.x},${cy}`;
        shapeEl = svgEl("polygon", { points: pts, class: "mermaid-node-shape is-diamond" });
      } else if (info.shape === "circle") {
        shapeEl = svgEl("ellipse", { cx, cy, rx: c.w / 2 - 6, ry: c.h / 2 + 2, class: "mermaid-node-shape" });
      } else {
        shapeEl = svgEl("rect", {
          x: c.x,
          y: c.y,
          width: c.w,
          height: c.h,
          rx: info.shape === "round" ? 20 : 8,
          class: "mermaid-node-shape",
        });
      }
      const labelEl = svgEl("text", {
        x: cx,
        y: cy + 4,
        class: "mermaid-node-label",
        "text-anchor": "middle",
      });
      const shortLabel = info.label.length > 20 ? `${info.label.slice(0, 19)}…` : info.label;
      labelEl.textContent = shortLabel;
      svgChildren.push(svgEl("g", { class: "mermaid-node" }, [shapeEl, labelEl]));
    }

    return svgEl(
      "svg",
      {
        class: "mermaid-svg",
        viewBox: `0 0 ${Math.round(width)} ${Math.round(height)}`,
        width: Math.round(width),
        height: Math.round(height),
        role: "img",
        "aria-label": "Mermaid 流程图",
      },
      svgChildren
    );
  }

  function parseMermaidSequence(codeText) {
    const lines = codeText.split("\n").map((l) => l.trim()).filter((l) => l && !l.startsWith("%%"));
    if (!lines.length || !/^sequenceDiagram\b/i.test(lines[0])) return null;

    const participants = new Map();
    const messages = [];
    const addParticipant = (id, label) => {
      const clean = String(id || "").trim();
      if (!clean) return;
      if (!participants.has(clean)) {
        participants.set(clean, label ? String(label).trim() : clean);
      } else if (label) {
        participants.set(clean, String(label).trim());
      }
    };

    for (let i = 1; i < lines.length; i += 1) {
      const line = lines[i];
      const pm = /^(?:participant|actor)\s+([a-zA-Z0-9_.-]+)(?:\s+as\s+(.+))?$/i.exec(line);
      if (pm) {
        addParticipant(pm[1], pm[2]);
        continue;
      }
      const mm = /^([a-zA-Z0-9_.-]+)\s*(-->>|->>|-->|->)\s*([a-zA-Z0-9_.-]+)\s*:\s*(.*)$/.exec(line);
      if (mm) {
        addParticipant(mm[1]);
        addParticipant(mm[3]);
        messages.push({
          from: mm[1],
          to: mm[3],
          dashed: mm[2].startsWith("--"),
          text: mm[4].trim(),
        });
      }
    }

    if (!participants.size || !messages.length) return null;
    const ids = Array.from(participants.keys());
    const colGap = 150;
    const padX = 48;
    const topY = 20;
    const boxW = 112;
    const boxH = 34;
    const rowGap = 44;
    const width = Math.max(320, padX * 2 + (ids.length - 1) * colGap + boxW);
    const height = topY + boxH + 24 + messages.length * rowGap + 24;

    const xOf = new Map();
    ids.forEach((id, idx) => xOf.set(id, padX + boxW / 2 + idx * colGap));

    const markerId = `soma-seq-${Math.random().toString(36).slice(2, 8)}`;
    const defs = svgEl("defs", {}, [
      svgEl(
        "marker",
        {
          id: markerId,
          viewBox: "0 0 10 10",
          refX: 8.5,
          refY: 5,
          markerWidth: 6,
          markerHeight: 6,
          orient: "auto-start-reverse",
        },
        [svgEl("path", { d: "M 0 1 L 10 5 L 0 9 z", class: "mermaid-arrow" })]
      ),
    ]);
    const children = [defs];

    for (const id of ids) {
      const cx = xOf.get(id);
      children.push(
        svgEl("line", {
          x1: cx,
          y1: topY + boxH,
          x2: cx,
          y2: height - 12,
          class: "mermaid-lifeline",
        })
      );
      children.push(
        svgEl("rect", {
          x: cx - boxW / 2,
          y: topY,
          width: boxW,
          height: boxH,
          rx: 7,
          class: "mermaid-node-shape",
        })
      );
      const t = svgEl("text", { x: cx, y: topY + 21, class: "mermaid-node-label", "text-anchor": "middle" });
      t.textContent = participants.get(id).slice(0, 14);
      children.push(t);
    }

    messages.forEach((msg, idx) => {
      const y = topY + boxH + 34 + idx * rowGap;
      const x1 = xOf.get(msg.from);
      const x2 = xOf.get(msg.to);
      const attrs = {
        x1,
        y1: y,
        x2,
        y2: y,
        class: "mermaid-edge",
        "marker-end": `url(#${markerId})`,
      };
      if (msg.dashed) attrs["stroke-dasharray"] = "5 4";
      children.push(svgEl("line", attrs));
      const t = svgEl("text", {
        x: (x1 + x2) / 2,
        y: y - 7,
        class: "mermaid-edge-label",
        "text-anchor": "middle",
      });
      t.textContent = msg.text.slice(0, 28);
      children.push(t);
    });

    return svgEl(
      "svg",
      {
        class: "mermaid-svg",
        viewBox: `0 0 ${Math.round(width)} ${Math.round(height)}`,
        width: Math.round(width),
        height: Math.round(height),
        role: "img",
        "aria-label": "Mermaid 时序图",
      },
      children
    );
  }

  function buildMermaidBlock(codeText) {
    const svg = parseMermaidFlowchart(codeText) || parseMermaidSequence(codeText);
    if (!svg) return buildPlainCodeBlock("mermaid", codeText);

    const copyBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs code-copy-btn", text: "Copy" });
    copyBtn.addEventListener("click", () => {
      copyCardText(codeText, copyBtn, "Copy", "已复制 Mermaid 源码");
    });

    const canvas = el("div", { className: "mermaid-canvas" }, [svg]);
    const pre = el("pre", { className: "code-block-pre is-hidden" });
    pre.textContent = codeText;

    let showingSource = false;
    const toggleBtn = el("button", {
      type: "button",
      className: "btn btn-ghost btn-xs mermaid-toggle-btn",
      text: "查看源码",
    });
    toggleBtn.addEventListener("click", () => {
      showingSource = !showingSource;
      canvas.classList.toggle("is-hidden", showingSource);
      pre.classList.toggle("is-hidden", !showingSource);
      toggleBtn.textContent = showingSource ? "查看图表" : "查看源码";
    });

    return el("div", { className: "code-block-wrap mermaid-block-wrap" }, [
      el("div", { className: "code-block-head" }, [
        el("span", { text: "mermaid · 离线渲染" }),
        el("div", { className: "code-head-actions" }, [toggleBtn, copyBtn]),
      ]),
      canvas,
      pre,
    ]);
  }

  function buildPlainCodeBlock(lang, codeText) {
    const copyBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs code-copy-btn", text: "Copy" });
    copyBtn.addEventListener("click", () => {
      copyCardText(codeText, copyBtn, "Copy", "已复制代码块");
    });
    const isDiff =
      lang.toLowerCase() === "diff" ||
      codeText.split("\n").some((l) => l.startsWith("@@ ") || l.startsWith("+++ ") || l.startsWith("--- "));
    const pre = el("pre", { className: "code-block-pre" });
    if (isDiff) {
      for (const line of codeText.split("\n")) {
        const cls = line.startsWith("+")
          ? "diff-line diff-add"
          : line.startsWith("-")
            ? "diff-line diff-del"
            : line.startsWith("@@")
              ? "diff-line diff-hunk"
              : "diff-line";
        pre.appendChild(el("span", { className: cls, text: line }));
      }
    } else {
      appendHighlightedCode(pre, lang, codeText);
    }
    return el("div", { className: "code-block-wrap" }, [
      el("div", { className: "code-block-head" }, [
        el("span", { text: lang || (isDiff ? "diff" : "code") }),
        copyBtn,
      ]),
      pre,
    ]);
  }

  function buildCodeBlock(lang, codeText) {
    if (String(lang || "").trim().toLowerCase() === "mermaid") {
      return buildMermaidBlock(codeText);
    }
    return buildPlainCodeBlock(lang || "", codeText);
  }

  function splitTableCells(line) {
    let trimmed = line.trim();
    if (trimmed.startsWith("|")) trimmed = trimmed.slice(1);
    if (trimmed.endsWith("|")) trimmed = trimmed.slice(0, -1);
    const cells = [];
    let cur = "";
    for (let i = 0; i < trimmed.length; i += 1) {
      if (trimmed[i] === "\\" && trimmed[i + 1] === "|") {
        cur += "|";
        i += 1;
      } else if (trimmed[i] === "|") {
        cells.push(cur.trim());
        cur = "";
      } else {
        cur += trimmed[i];
      }
    }
    cells.push(cur.trim());
    return cells;
  }

  function parseTableAlignment(sepLine) {
    const cells = splitTableCells(sepLine);
    if (!cells.length) return null;
    const aligns = [];
    for (const c of cells) {
      if (!/^:?-{3,}:?$/.test(c)) return null;
      if (c.startsWith(":") && c.endsWith(":")) aligns.push("center");
      else if (c.endsWith(":")) aligns.push("right");
      else aligns.push("left");
    }
    return aligns;
  }

  function renderPlainBlocks(container, text) {
    const lines = String(text || "").split("\n");
    const listStack = []; // [{ tag, el, indent, lastLi }]
    const flushLists = (targetIndent) => {
      while (listStack.length > 0 && (targetIndent === undefined || listStack[listStack.length - 1].indent > targetIndent)) {
        const top = listStack.pop();
        if (listStack.length === 0) container.appendChild(top.el);
      }
    };

    let quoteLines = [];
    const flushQuote = () => {
      if (!quoteLines.length) return;
      const q = el("blockquote", { className: "rich-quote" });
      quoteLines.forEach((ql, idx) => {
        if (idx > 0) q.appendChild(document.createElement("br"));
        appendInlineRich(q, ql);
      });
      container.appendChild(q);
      quoteLines = [];
    };

    let i = 0;
    while (i < lines.length) {
      const rawLine = lines[i].trimEnd();
      const trimmed = rawLine.trim();

      if (!trimmed) {
        flushQuote();
        flushLists(undefined);
        i += 1;
        continue;
      }

      // Multi-line display math: $$ ... $$
      if (trimmed.startsWith("$$")) {
        flushQuote();
        flushLists(undefined);
        if (trimmed.endsWith("$$") && trimmed.length > 4) {
          container.appendChild(buildMathNode(trimmed.slice(2, -2), true));
          i += 1;
          continue;
        }
        const buf = [trimmed.slice(2)];
        i += 1;
        while (i < lines.length) {
          const cur = lines[i].trimEnd();
          const closeIdx = cur.indexOf("$$");
          if (closeIdx !== -1) {
            buf.push(cur.slice(0, closeIdx));
            i += 1;
            break;
          }
          buf.push(cur);
          i += 1;
        }
        container.appendChild(buildMathNode(buf.join("\n"), true));
        continue;
      }

      // GFM Table: header row + separator row
      if (rawLine.includes("|") && i + 1 < lines.length && lines[i + 1].includes("|")) {
        const aligns = parseTableAlignment(lines[i + 1]);
        if (aligns) {
          flushQuote();
          flushLists(undefined);
          const headerCells = splitTableCells(rawLine);
          const theadRow = el("tr");
          aligns.forEach((align, idx) => {
            const th = el("th");
            if (align !== "left") th.style.textAlign = align;
            appendInlineRich(th, headerCells[idx] || "");
            theadRow.appendChild(th);
          });
          const tbody = el("tbody");
          i += 2;
          while (i < lines.length && lines[i].trim() && lines[i].includes("|")) {
            const rowCells = splitTableCells(lines[i]);
            const tr = el("tr");
            aligns.forEach((align, idx) => {
              const td = el("td");
              if (align !== "left") td.style.textAlign = align;
              appendInlineRich(td, rowCells[idx] || "");
              tr.appendChild(td);
            });
            tbody.appendChild(tr);
            i += 1;
          }
          const table = el("table", { className: "rich-table" }, [el("thead", {}, [theadRow]), tbody]);
          const colCount = Math.max(aligns.length, headerCells.length);
          const wrapper = el(
            "div",
            {
              className: colCount >= 4 ? "table-wrapper md-table-wide" : "table-wrapper",
              tabindex: "0",
              role: "region",
              "aria-label": "Markdown 数据表",
            },
            [table]
          );
          container.appendChild(wrapper);
          continue;
        }
      }

      // Blockquote
      if (trimmed.startsWith(">")) {
        flushLists(undefined);
        quoteLines.push(trimmed.replace(/^>\s?/, ""));
        i += 1;
        continue;
      }
      flushQuote();

      // Horizontal rule
      if (/^\s*(?:---|\*\*\*|___)\s*$/.test(rawLine)) {
        flushLists(undefined);
        container.appendChild(el("hr", { className: "rich-hr" }));
        i += 1;
        continue;
      }

      // Nested UL / OL & task list items
      const expanded = rawLine.replace(/\t/g, "  ");
      const listMatch = /^(\s*)([-*]|\d+\.)\s+(.*)$/.exec(expanded);
      if (listMatch) {
        const indent = listMatch[1].length;
        const marker = listMatch[2];
        const tag = marker === "-" || marker === "*" ? "ul" : "ol";
        const bodyText = listMatch[3];

        while (listStack.length > 0 && listStack[listStack.length - 1].indent > indent) {
          const popped = listStack.pop();
          if (listStack.length === 0) container.appendChild(popped.el);
        }
        let top = listStack[listStack.length - 1];
        if (!top || indent > top.indent) {
          const newList = el(tag, { className: tag === "ol" ? "rich-list rich-ol" : "rich-list" });
          if (top && top.lastLi) top.lastLi.appendChild(newList);
          top = { tag, el: newList, indent, lastLi: null };
          listStack.push(top);
        } else if (top.tag !== tag) {
          const popped = listStack.pop();
          if (listStack.length === 0) container.appendChild(popped.el);
          const parent = listStack[listStack.length - 1];
          const newList = el(tag, { className: tag === "ol" ? "rich-list rich-ol" : "rich-list" });
          if (parent && parent.lastLi) parent.lastLi.appendChild(newList);
          top = { tag, el: newList, indent, lastLi: null };
          listStack.push(top);
        }

        const taskMatch = /^\[([ xX])\]\s+(.*)$/.exec(bodyText);
        const li = el("li");
        if (taskMatch) {
          li.className = "rich-task-item";
          const cb = el("input", {
            type: "checkbox",
            className: "rich-task-check",
            checked: taskMatch[1].toLowerCase() === "x",
            disabled: true,
            "aria-label": taskMatch[1].toLowerCase() === "x" ? "已完成" : "未完成",
          });
          li.appendChild(cb);
          const span = el("span");
          appendInlineRich(span, taskMatch[2]);
          li.appendChild(span);
        } else {
          appendInlineRich(li, bodyText);
        }
        top.el.appendChild(li);
        top.lastLi = li;
        i += 1;
        continue;
      }

      flushLists(undefined);

      const hMatch = /^(#{1,6})\s+(.*)$/.exec(trimmed);
      if (hMatch) {
        const level = Math.min(4, hMatch[1].length);
        const heading = el("div", { className: `rich-heading rich-h${level}` });
        appendInlineRich(heading, hMatch[2]);
        container.appendChild(heading);
        i += 1;
        continue;
      }

      const p = el("p", { className: "rich-p" });
      appendInlineRich(p, trimmed);
      container.appendChild(p);
      i += 1;
    }

    flushQuote();
    flushLists(undefined);
  }

  const incrementalRenderCache = new WeakMap();

  function splitMarkdownBlocks(fullText) {
    const raw = String(fullText || "").replace(/\r\n/g, "\n");
    if (!raw.trim()) return [];
    const lines = raw.split("\n");
    const blocks = [];
    let i = 0;

    while (i < lines.length) {
      const rawLine = lines[i].trimEnd();
      const trimmed = rawLine.trim();

      if (!trimmed) {
        i += 1;
        continue;
      }

      // Fenced code block (``` or ~~~)
      const fenceOpen = /^(`{3,}|~{3,})([^\n]*)$/.exec(trimmed);
      if (fenceOpen) {
        const fenceChars = fenceOpen[1];
        const fenceChar = fenceChars[0];
        const fenceLen = fenceChars.length;
        const lang = fenceOpen[2].trim().split(/\s+/)[0] || "";
        const startIdx = i;
        const codeLines = [];
        i += 1;
        while (i < lines.length) {
          const curTrimmed = lines[i].trim();
          const closeMatch = new RegExp(`^${fenceChar}{${fenceLen},}$`).test(curTrimmed);
          if (closeMatch) {
            i += 1;
            break;
          }
          codeLines.push(lines[i]);
          i += 1;
        }
        blocks.push({
          type: "code",
          lang,
          code: codeLines.join("\n"),
          raw: lines.slice(startIdx, i).join("\n"),
        });
        continue;
      }

      // Display math block: $$ ... $$
      if (trimmed.startsWith("$$")) {
        const startIdx = i;
        if (trimmed.endsWith("$$") && trimmed.length > 4) {
          blocks.push({
            type: "math",
            expr: trimmed.slice(2, -2).trim(),
            raw: lines[i],
          });
          i += 1;
          continue;
        }
        const buf = [trimmed.slice(2)];
        i += 1;
        while (i < lines.length) {
          const cur = lines[i].trimEnd();
          const closeIdx = cur.indexOf("$$");
          if (closeIdx !== -1) {
            buf.push(cur.slice(0, closeIdx));
            i += 1;
            break;
          }
          buf.push(cur);
          i += 1;
        }
        blocks.push({
          type: "math",
          expr: buf.join("\n").trim(),
          raw: lines.slice(startIdx, i).join("\n"),
        });
        continue;
      }

      // GFM Table
      if (rawLine.includes("|") && i + 1 < lines.length && lines[i + 1].includes("|")) {
        const aligns = parseTableAlignment(lines[i + 1]);
        if (aligns) {
          const startIdx = i;
          i += 2;
          while (i < lines.length) {
            const t = lines[i].trim();
            if (!t || !lines[i].includes("|") || /^(`{3,}|~{3,})/.test(t) || t.startsWith("$$")) {
              break;
            }
            i += 1;
          }
          blocks.push({
            type: "table",
            raw: lines.slice(startIdx, i).join("\n"),
          });
          continue;
        }
      }

      // Heading
      if (/^#{1,6}\s+/.test(trimmed)) {
        blocks.push({
          type: "heading",
          raw: rawLine,
        });
        i += 1;
        continue;
      }

      // Horizontal rule
      if (/^\s*(?:---|\*\*\*|___)\s*$/.test(rawLine)) {
        blocks.push({
          type: "hr",
          raw: rawLine,
        });
        i += 1;
        continue;
      }

      // Blockquote
      if (trimmed.startsWith(">")) {
        const startIdx = i;
        i += 1;
        while (i < lines.length && lines[i].trim().startsWith(">")) {
          i += 1;
        }
        blocks.push({
          type: "quote",
          raw: lines.slice(startIdx, i).join("\n"),
        });
        continue;
      }

      // List (UL / OL / nested / task list)
      const expanded = rawLine.replace(/\t/g, "  ");
      const firstListMatch = /^(\s*)([-*]|\d+\.)\s+/.exec(expanded);
      if (firstListMatch) {
        const startIdx = i;
        const rootIndent = firstListMatch[1].length;
        const rootTag = firstListMatch[2] === "-" || firstListMatch[2] === "*" ? "ul" : "ol";
        i += 1;
        while (i < lines.length) {
          const curRaw = lines[i].trimEnd();
          if (!curRaw.trim()) break;
          const curExp = curRaw.replace(/\t/g, "  ");
          const lm = /^(\s*)([-*]|\d+\.)\s+/.exec(curExp);
          if (!lm) break;
          const curIndent = lm[1].length;
          const curTag = lm[2] === "-" || lm[2] === "*" ? "ul" : "ol";
          if (curIndent <= rootIndent && curTag !== rootTag) break;
          i += 1;
        }
        blocks.push({
          type: "list",
          raw: lines.slice(startIdx, i).join("\n"),
        });
        continue;
      }

      // Paragraph (consecutive plain lines until blank line or another block opener)
      const startIdx = i;
      i += 1;
      while (i < lines.length) {
        const nextRaw = lines[i].trimEnd();
        const nextTrim = nextRaw.trim();
        if (!nextTrim) break;
        if (
          /^(`{3,}|~{3,})/.test(nextTrim) ||
          nextTrim.startsWith("$$") ||
          /^#{1,6}\s+/.test(nextTrim) ||
          /^\s*(?:---|\*\*\*|___)\s*$/.test(nextRaw) ||
          nextTrim.startsWith(">") ||
          /^(\s*)([-*]|\d+\.)\s+/.test(nextRaw.replace(/\t/g, "  "))
        ) {
          break;
        }
        if (nextRaw.includes("|") && i + 1 < lines.length && lines[i + 1].includes("|") && parseTableAlignment(lines[i + 1])) {
          break;
        }
        i += 1;
      }
      blocks.push({
        type: "paragraph",
        raw: lines.slice(startIdx, i).join("\n"),
      });
    }

    return blocks;
  }

  function renderMarkdownBlock(block) {
    if (block.type === "code") {
      return buildCodeBlock(block.lang || "", block.code || "");
    }
    if (block.type === "math") {
      return buildMathNode(block.expr || "", true);
    }
    if (block.type === "paragraph") {
      const p = el("p", { className: "rich-p" });
      const pLines = String(block.raw || "").split("\n");
      pLines.forEach((line, idx) => {
        if (idx > 0) p.appendChild(document.createElement("br"));
        appendInlineRich(p, line.trim());
      });
      return p;
    }
    const scratch = document.createElement("div");
    renderPlainBlocks(scratch, block.raw);
    if (scratch.childNodes.length === 1) {
      return scratch.firstChild;
    }
    const wrapper = el("div", { className: "md-block" });
    while (scratch.firstChild) {
      wrapper.appendChild(scratch.firstChild);
    }
    return wrapper;
  }

  function renderRichTextIncremental(container, fullText) {
    if (!container) return;
    const raw = String(fullText || "");
    const parsedBlocks = splitMarkdownBlocks(raw);
    if (!parsedBlocks.length) {
      container.replaceChildren();
      incrementalRenderCache.set(container, { blocks: [] });
      return;
    }

    const cached = incrementalRenderCache.get(container) || { blocks: [] };
    const freezeLimit = Math.max(0, parsedBlocks.length - 2);
    const nextBlocks = [];

    for (let i = 0; i < parsedBlocks.length; i += 1) {
      const blk = parsedBlocks[i];
      const key = `${blk.type}\0${blk.raw}`;
      const prev = i < cached.blocks.length ? cached.blocks[i] : null;
      const existingChild = container.childNodes[i] || null;

      if (
        i < freezeLimit &&
        prev &&
        prev.key === key &&
        prev.node &&
        prev.node.parentNode === container &&
        existingChild === prev.node
      ) {
        nextBlocks.push(prev);
        continue;
      }

      const node = renderMarkdownBlock(blk);
      if (existingChild) {
        container.replaceChild(node, existingChild);
      } else {
        container.appendChild(node);
      }
      nextBlocks.push({ key, node });
    }

    while (container.childNodes.length > nextBlocks.length) {
      container.removeChild(container.lastChild);
    }

    incrementalRenderCache.set(container, { blocks: nextBlocks });
  }

  function renderRichText(container, text) {
    incrementalRenderCache.delete(container);
    container.replaceChildren();
    const raw = String(text || "");
    const fence = /```([a-zA-Z0-9_-]*)\n([\s\S]*?)```/g;
    let last = 0;
    let m;
    while ((m = fence.exec(raw)) !== null) {
      if (m.index > last) renderPlainBlocks(container, raw.slice(last, m.index));
      container.appendChild(buildCodeBlock(m[1] || "", m[2].replace(/\n$/, "")));
      last = fence.lastIndex;
    }
    if (last < raw.length) renderPlainBlocks(container, raw.slice(last));
  }

  Object.assign(UI, {
    safeLinkHref,
    extractWorkspaceFileRef,
    buildMathNode,
    appendHighlightedCode,
    buildMermaidBlock,
    appendInlineRich,
    flashCopyButton,
    copyCardText,
    buildCodeBlock,
    renderPlainBlocks,
    splitMarkdownBlocks,
    renderRichTextIncremental,
    renderRichText,
  });
})();
