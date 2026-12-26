// Lightweight SQL tokenizer + highlighter for the local editor overlay. No parser, no CDN: a
// single scanning regex classifies tokens well enough for readability, not for validating SQL.

export const KEYWORDS = new Set([
  'select', 'from', 'where', 'join', 'inner', 'left', 'right', 'full', 'outer', 'cross', 'lateral',
  'on', 'using', 'group', 'by', 'order', 'having', 'limit', 'offset', 'fetch', 'first', 'next', 'rows', 'only',
  'insert', 'into', 'values', 'update', 'set', 'delete', 'merge', 'returning',
  'create', 'alter', 'drop', 'table', 'index', 'view', 'materialized', 'schema', 'extension', 'sequence',
  'function', 'procedure', 'trigger', 'language', 'returns', 'as', 'replace', 'if', 'exists',
  'and', 'or', 'not', 'null', 'is', 'in', 'any', 'all', 'some', 'between', 'like', 'ilike', 'similar',
  'distinct', 'union', 'intersect', 'except', 'case', 'when', 'then', 'else', 'end', 'with', 'recursive',
  'conflict', 'do', 'nothing', 'cascade', 'restrict', 'primary', 'key', 'foreign', 'references',
  'unique', 'check', 'default', 'constraint', 'begin', 'commit', 'rollback', 'transaction', 'savepoint',
  'explain', 'analyze', 'vacuum', 'grant', 'revoke', 'to', 'over', 'partition', 'window', 'filter',
  'true', 'false', 'unknown', 'asc', 'desc', 'nulls', 'last', 'array', 'cast', 'collate', 'concurrently',
  'temporary', 'temp', 'unlogged', 'owner', 'current_user', 'current_date', 'current_timestamp',
]);

const TYPES = new Set([
  'int', 'integer', 'bigint', 'smallint', 'serial', 'bigserial', 'smallserial', 'numeric', 'decimal',
  'real', 'double', 'precision', 'money', 'text', 'varchar', 'character', 'char', 'boolean', 'bool',
  'date', 'time', 'timestamp', 'timestamptz', 'interval', 'json', 'jsonb', 'uuid', 'bytea', 'point',
  'inet', 'cidr', 'macaddr', 'xml', 'tsvector', 'tsquery', 'varying', 'zone',
]);

const TOKEN_PATTERN = new RegExp(
  [
    '(?<comment>--[^\\n]*|/\\*[\\s\\S]*?\\*/)',
    '(?<dollar>\\$(\\w*)\\$[\\s\\S]*?\\$\\2\\$)',
    "(?<string>'(?:[^']|'')*')",
    '(?<qident>"(?:[^"]|"")*")',
    '(?<param>\\$\\d+)',
    '(?<number>\\b\\d+\\.?\\d*(?:[eE][+-]?\\d+)?\\b)',
    '(?<word>\\b[A-Za-z_][A-Za-z0-9_]*\\b)',
  ].join('|'),
  'g',
);

const ESCAPE_MAP = { '&': '&amp;', '<': '&lt;', '>': '&gt;' };
const escapeHtml = (text) => text.replace(/[&<>]/g, (char) => ESCAPE_MAP[char]);

export function tokenizeSql(sql) {
  const tokens = [];
  let lastIndex = 0;
  TOKEN_PATTERN.lastIndex = 0;
  let match;
  while ((match = TOKEN_PATTERN.exec(sql))) {
    if (match.index > lastIndex) tokens.push({ type: 'plain', value: sql.slice(lastIndex, match.index) });
    const groups = match.groups;
    if (groups.comment !== undefined) tokens.push({ type: 'comment', value: groups.comment });
    else if (groups.dollar !== undefined) tokens.push({ type: 'string', value: groups.dollar });
    else if (groups.string !== undefined) tokens.push({ type: 'string', value: groups.string });
    else if (groups.qident !== undefined) tokens.push({ type: 'ident', value: groups.qident });
    else if (groups.param !== undefined) tokens.push({ type: 'param', value: groups.param });
    else if (groups.number !== undefined) tokens.push({ type: 'number', value: groups.number });
    else if (groups.word !== undefined) {
      const lower = groups.word.toLowerCase();
      if (KEYWORDS.has(lower)) tokens.push({ type: 'keyword', value: groups.word });
      else if (TYPES.has(lower)) tokens.push({ type: 'type', value: groups.word });
      else {
        const followedByParen = /^\s*\(/.test(sql.slice(TOKEN_PATTERN.lastIndex));
        tokens.push({ type: followedByParen ? 'function' : 'plain', value: groups.word });
      }
    }
    lastIndex = TOKEN_PATTERN.lastIndex;
  }
  if (lastIndex < sql.length) tokens.push({ type: 'plain', value: sql.slice(lastIndex) });
  return tokens;
}

function highlightSqlFragment(sql) {
  let html = '';
  for (const token of tokenizeSql(sql)) {
    const text = escapeHtml(token.value);
    html += token.type === 'plain' ? text : `<span class="sql-tok-${token.type}">${text}</span>`;
  }
  return html;
}

export function highlightSql(sql) {
  const html = highlightSqlFragment(sql);
  // A trailing newline is invisible in a <pre>, so the overlay would be one line shorter than the
  // textarea and scroll out of sync on the last line. Pad it so both share the same line count.
  return sql.endsWith('\n') ? `${html}\n` : html;
}

// Splits at each `;` that ends a statement, as psql does: not in quotes, comments, parentheses
// (`CREATE RULE`) or the body of a `BEGIN ATOMIC` function.
export function splitSqlStatements(sql) {
  const statements = [];
  let parentheses = 0;
  let previousWord = '';
  let atomic = false;
  let cases = 0;
  let start = 0;
  let index = 0;
  let state = 'normal';
  let blockDepth = 0;
  let dollarDelimiter = '';
  let singleQuoteBackslashEscapes = false;
  while (index < sql.length) {
    const current = sql[index];
    const next = sql[index + 1];
    if (state === 'line-comment') {
      if (current === '\n') state = 'normal';
      index += 1;
      continue;
    }
    if (state === 'block-comment') {
      if (current === '/' && next === '*') { blockDepth += 1; index += 2; continue; }
      if (current === '*' && next === '/') {
        blockDepth -= 1;
        index += 2;
        if (blockDepth === 0) state = 'normal';
        continue;
      }
      index += 1;
      continue;
    }
    if (state === 'single-quote') {
      if (singleQuoteBackslashEscapes && current === '\\') { index += Math.min(2, sql.length - index); continue; }
      if (current === "'" && next === "'") { index += 2; continue; }
      if (current === "'") state = 'normal';
      index += 1;
      continue;
    }
    if (state === 'double-quote') {
      if (current === '"' && next === '"') { index += 2; continue; }
      if (current === '"') state = 'normal';
      index += 1;
      continue;
    }
    if (state === 'dollar-quote') {
      if (sql.startsWith(dollarDelimiter, index)) {
        index += dollarDelimiter.length;
        state = 'normal';
      } else {
        index += 1;
      }
      continue;
    }
    if (current === '-' && next === '-') { state = 'line-comment'; index += 2; continue; }
    if (current === '/' && next === '*') { state = 'block-comment'; blockDepth = 1; index += 2; continue; }
    if (current === "'") {
      const prefix = sql[index - 1];
      const beforePrefix = sql[index - 2];
      singleQuoteBackslashEscapes = (prefix === 'e' || prefix === 'E') && (beforePrefix === undefined || !/[A-Za-z0-9_$]/.test(beforePrefix));
      state = 'single-quote';
      index += 1;
      continue;
    }
    if (current === '"') { state = 'double-quote'; index += 1; continue; }
    if (current === '$') {
      const delimiter = sql.slice(index).match(/^\$(?:[A-Za-z_][A-Za-z0-9_]*)?\$/)?.[0];
      if (delimiter) { dollarDelimiter = delimiter; state = 'dollar-quote'; index += delimiter.length; continue; }
    }
    if (/[A-Za-z_\u0080-\uffff]/.test(current)) {
      let end = index + 1;
      while (end < sql.length && /[A-Za-z0-9_$\u0080-\uffff]/.test(sql[end])) end += 1;
      const word = sql.slice(index, end).toLowerCase();
      if (word === 'atomic' && previousWord === 'begin') { atomic = true; cases = 0; }
      else if (atomic && word === 'case') cases += 1;
      else if (atomic && word === 'end') { if (cases) cases -= 1; else atomic = false; }
      previousWord = word;
      index = end;
      continue;
    }
    if (current === '(') parentheses += 1;
    else if (current === ')') parentheses = Math.max(0, parentheses - 1);
    if (current === ';' && !parentheses && !atomic) {
      statements.push(sql.slice(start, index + 1));
      start = index + 1;
      previousWord = '';
    }
    index += 1;
  }
  if (start < sql.length) statements.push(sql.slice(start));
  return statements;
}

// `current` is the index of the statement to mark, if any.
export function highlightSqlIncremental(sql, previousCache = [], current = -1) {
  const reusable = new Map();
  for (const entry of previousCache) {
    const entries = reusable.get(entry.sql) || [];
    entries.push(entry.html);
    reusable.set(entry.sql, entries);
  }
  let reused = 0;
  const cache = splitSqlStatements(sql).map((statement) => {
    const entries = reusable.get(statement);
    if (entries?.length) {
      reused += 1;
      return { sql: statement, html: entries.shift() };
    }
    return { sql: statement, html: highlightSqlFragment(statement) };
  });
  // Blank space around a statement is never inside a token, so it can be told apart in the HTML.
  let html = cache.map((entry, index) => (index === current
    ? entry.html.replace(/^(\s*)([\s\S]*?)(\s*)$/, '$1<span class="sql-current-statement">$2</span>$3')
    : entry.html)).join('');
  if (sql.endsWith('\n')) html += '\n';
  return { html, cache, reused };
}
