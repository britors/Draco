import { splitSqlStatements, tokenizeSql } from './sql-highlight.js';

function hasCode(sql) {
  return tokenizeSql(sql).some((token) => token.type !== 'comment' && /[^\s;]/.test(token.value));
}

// The statement a run without selection executes: the one that holds the cursor. Right after a
// `;`, on the same line, it is still the statement that just ended; where there is no statement,
// it is the previous one, or the next when there is none before. `null` for an editor without SQL.
export function statementAt(sql, position) {
  const statements = splitSqlStatements(sql);
  const starts = [];
  let offset = 0;
  for (const statement of statements) { starts.push(offset); offset += statement.length; }
  let index = statements.findIndex((statement, item) => position <= starts[item] + statement.length);
  if (index === -1) index = statements.length - 1;
  if (index > 0 && /^[^\S\n]*$/.test(sql.slice(starts[index], position))) index -= 1;
  let found = index;
  while (found >= 0 && !hasCode(statements[found])) found -= 1;
  if (found < 0) found = statements.findIndex((statement, item) => item > index && hasCode(statement));
  if (found < 0) return null;
  return { index: found, sql: statements[found].trim(), only: !statements.some((statement, item) => item !== found && hasCode(statement)) };
}
