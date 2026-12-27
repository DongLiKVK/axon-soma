(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { el } = UI;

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

  Object.assign(UI, {
    normalizeLangFamily,
    readBraceGroup,
    appendMathExpr,
    buildMathNode,
    emitToken,
    appendHighlightedCode,
  });
})();
