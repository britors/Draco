import assert from 'node:assert/strict';
import { test } from 'node:test';
import { highlightSqlIncremental, splitSqlStatements } from '../dist/sql-highlight.js';
import { statementAt } from '../dist/sql-statement.js';

// `|` marks the cursor.
function at(marked) {
  const position = marked.indexOf('|');
  return statementAt(marked.replace('|', ''), position)?.sql ?? null;
}

test('the statement under the cursor is found', () => {
  assert.equal(at('SELECT 1;\nSEL|ECT 2;\nSELECT 3;'), 'SELECT 2;');
  assert.equal(at('SELECT 1;|\nSELECT 2;'), 'SELECT 1;');
  assert.equal(at('SELECT 1;  |\nSELECT 2;'), 'SELECT 1;');
  assert.equal(at('SELECT 1;\n|SELECT 2;'), 'SELECT 2;');
  assert.equal(at('SELECT 1; SELECT 2|'), 'SELECT 2');
  assert.equal(at('|SELECT 1; SELECT 2'), 'SELECT 1;');
});

test('blank space and comments belong to a neighbour', () => {
  assert.equal(at('SELECT 1;\n\n|\n'), 'SELECT 1;');
  assert.equal(at('SELECT 1;\n-- done |; really\n'), 'SELECT 1;');
  assert.equal(at('|;\nSELECT 2;'), 'SELECT 2;');
  assert.equal(at(' |\n-- nothing'), null);
  assert.equal(at('|'), null);
});

test('separators inside quotes, dollar bodies, comments and parentheses do not split', () => {
  const body = "CREATE FUNCTION f() RETURNS void AS $x$ BEGIN DELETE FROM a; END $x$ LANGUAGE plpgsql;";
  assert.equal(at(body.replace('DELETE', 'DEL|ETE') + ' SELECT 1;'), body);
  assert.equal(at("SELECT 'a;|b'; SELECT 2;"), "SELECT 'a;b';");
  assert.equal(at('SELECT "a;|b"; SELECT 2;'), 'SELECT "a;b";');
  assert.equal(at('SELECT /* ; */ |1; SELECT 2;'), 'SELECT /* ; */ 1;');
  const rule = 'CREATE RULE r AS ON DELETE TO t DO ALSO (DELETE FROM a; DELETE FROM b);';
  assert.equal(at(rule.replace('FROM b', 'FR|OM b') + ' SELECT 1;'), rule);
});

test('a statement of a BEGIN ATOMIC body never runs alone', () => {
  const body = 'CREATE FUNCTION f() RETURNS int BEGIN ATOMIC DELETE FROM a; SELECT CASE WHEN true THEN 1 END; END;';
  assert.equal(at(`${body.replace('DELETE', 'DEL|ETE')}\nSELECT 2;`), body);
  assert.equal(at(`${body}\nSELECT |2;`), 'SELECT 2;');
  assert.equal(at('BEGIN; DEL|ETE FROM a; END;'), 'DELETE FROM a;');
});

test('splitting keeps every character', () => {
  const sql = 'BEGIN;\nSELECT (1;\n2); x$1$ ; END;\n--fim';
  assert.equal(splitSqlStatements(sql).join(''), sql);
});

test('only the current statement is marked, without its outer blank space', () => {
  const { html } = highlightSqlIncremental('a;\n\nb;\n', [], 1);
  assert.equal(html, 'a;\n\n<span class="sql-current-statement">b;</span>\n\n');
  assert.doesNotMatch(highlightSqlIncremental('a; b;').html, /sql-current-statement/);
});
