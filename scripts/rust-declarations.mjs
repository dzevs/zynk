// This indexes declaration names and their lexical scopes, not Rust types or
// macro expansions. Comments, literals and attribute/macro arguments cannot
// establish the presence of a carried symbol.
function tokens(source) {
  const words = [];
  const raw = /[bc]?r(#*)"/y;
  const token = /(?:[bc]?"(?:\\[\s\S]|[^"\\])*"|b?'(?:\\(?:u\{[^}]*\}|x[0-9a-fA-F]{2}|[\s\S])|[^'\\\n])')|(?:r#)?[a-zA-Z_]\w*|::|\s+|./gys;
  let offset = 0;
  while (offset < source.length) {
    if (source.startsWith('//', offset)) {
      const end = source.indexOf('\n', offset);
      offset = end < 0 ? source.length : end + 1;
    } else if (source.startsWith('/*', offset)) {
      offset += 2;
      for (let depth = 1; depth > 0 && offset < source.length;) {
        if (source.startsWith('/*', offset)) { depth++; offset += 2; }
        else if (source.startsWith('*/', offset)) { depth--; offset += 2; }
        else offset++;
      }
    } else {
      raw.lastIndex = offset;
      const literal = raw.exec(source);
      if (literal) {
        const close = '"' + literal[1];
        const end = source.indexOf(close, raw.lastIndex);
        offset = end < 0 ? source.length : end + close.length;
        words.push('<literal>');
      } else {
        token.lastIndex = offset;
        const [word] = token.exec(source);
        offset = token.lastIndex;
        if (/\S/.test(word)) words.push(/["']$/.test(word) && word.length > 1 ? '<literal>' : word);
      }
    }
  }
  return words;
}

const normal = name => name.replace(/\s/g, '');
const suffix = {
  fn: ['(', '<'],
  struct: ['(', '<', '{', ';', 'where'],
  enum: ['<', '{', 'where'],
  union: ['<', '{', 'where'],
  mod: ['{', ';'],
  trait: ['<', ':', '{', 'where'],
  type: ['<', ':', '=', ';', 'where'],
  const: [':'],
  static: [':'],
};
const identifier = /^(?:r#)?[a-zA-Z_]\w*$/;

function implScope(words, start) {
  let depth = 0;
  let genericsEnd = start;
  let separator = -1;
  let end = start;
  for (; end < words.length; end++) {
    const word = words[end];
    if (word === '{' || word === ';') break;
    if (word === '<') depth++;
    if (word === '>' && --depth === 0 && words[start] === '<' && genericsEnd === start) {
      genericsEnd = end + 1;
    }
    if (depth === 0 && word === 'for') separator = end;
    if (depth === 0 && word === 'where') break;
  }
  const target = words.slice(separator < 0 ? genericsEnd : separator + 1, end).join('');
  if (!target) return null;
  return 'impl' + target + (separator < 0 ? '' : 'as' + words.slice(genericsEnd, separator).join(''));
}

export function rustDeclarations(source) {
  const words = tokens(source);
  const seen = new Set();
  const scopes = [''];
  const groups = [];
  let item = null;
  for (const [i, word] of words.entries()) {
    if (word === '(' || word === '[') { groups.push(word === '(' ? ')' : ']'); continue; }
    if (groups.length) {
      if (word === groups.at(-1)) groups.pop();
      continue;
    }
    const scope = scopes.at(-1);
    if (word === '{') { scopes.push(item?.scope ?? null); item = null; continue; }
    if (word === '}') { scopes.pop(); item = null; continue; }
    if (word === ';') { item = null; continue; }
    if (scope == null || item) continue;
    const qualify = name => scope ? scope + '::' + name : name;
    if (word === 'impl') {
      const name = implScope(words, i + 1);
      if (name) item = { scope: qualify(name) };
      continue;
    }
    const nameIndex = i + (word === 'static' && words[i + 1] === 'mut' ? 2 : 1);
    const name = words[nameIndex];
    if (Object.hasOwn(suffix, word) && identifier.test(name ?? '') && suffix[word].includes(words[nameIndex + 1])) {
      const path = qualify(word === 'trait' ? 'trait' + name : name);
      seen.add(path);
      if (word === 'trait') seen.add(qualify(name));
      item = { scope: ['fn', 'mod', 'trait'].includes(word) ? path : null };
    }
  }
  return { has: symbol => seen.has(normal(symbol)) };
}
