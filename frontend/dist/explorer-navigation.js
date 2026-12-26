export function quoteSqlIdentifier(value) {
  return `"${String(value).replaceAll('"', '""')}"`;
}

export function schemaObjectSql(schema, object) {
  const qualified = `${quoteSqlIdentifier(schema)}.${quoteSqlIdentifier(object.name)}`;
  if (object.kind === 'function') {
    return `-- Add any required arguments before running\nSELECT ${qualified}();`;
  }
  if (object.kind === 'procedure') {
    return `-- Add any required arguments before running\nCALL ${qualified}();`;
  }
  if (object.kind === 'sequence') {
    return `SELECT * FROM ${qualified};`;
  }
  return null;
}

export function groupSchemaObjects(objects = []) {
  return {
    programming: objects.filter((object) => ['function', 'procedure', 'trigger'].includes(object.kind)),
    sequences: objects.filter((object) => object.kind === 'sequence'),
  };
}

// Words PostgreSQL does not accept as a table name without quotes.
const RESERVED = new Set(`all analyse analyze and any array as asc asymmetric authorization binary both case cast check
  collate collation column concurrently constraint create cross current_catalog current_date current_role current_schema
  current_time current_timestamp current_user default deferrable desc distinct do else end except false fetch for foreign
  freeze from full grant group having ilike in initially inner intersect into is isnull join lateral leading left like
  limit localtime localtimestamp natural not notnull null offset on only or order outer overlaps placing primary
  references returning right select session_user similar some symmetric system_user table tablesample then to trailing
  true union unique user using variadic verbose when where window with`.split(/\s+/));

// Copied and dragged names are quoted only when PostgreSQL needs it.
export function sqlName(name) {
  return /^[a-z_][a-z0-9_]*$/.test(name) && !RESERVED.has(name) ? name : quoteSqlIdentifier(name);
}

export function qualifiedName(schema, name) {
  return `${sqlName(schema)}.${sqlName(name)}`;
}

export function tableSelectSql(schema, table) {
  return `SELECT *\nFROM ${quoteSqlIdentifier(schema)}.${quoteSqlIdentifier(table)}\nLIMIT 100;`;
}

const SCHEMA_GROUPS = ['table', 'view', 'function', 'procedure', 'trigger', 'sequence'];

// Only the kinds the schema really has, always in the same order.
export function schemaGroups(tables = [], objects = []) {
  const entries = [...tables, ...objects];
  return SCHEMA_GROUPS
    .map((kind) => ({ kind, items: entries.filter((entry) => entry.kind === kind) }))
    .filter((group) => group.items.length);
}

// Actions of an Explorer row; `null` separates groups. Writes are disabled on read-only connections
// and objects owned by an extension cannot be deleted.
export function explorerMenuActions(kind, { readOnly = false, extension = false, open = false, current = false } = {}) {
  const write = (id, options = {}) => ({ id, disabled: readOnly, ...options });
  const remove = { id: 'delete', disabled: readOnly || extension, danger: true };
  const edit = { id: 'editDefinition' };
  switch (kind) {
    case 'table':
      return [{ id: 'viewData' }, { id: 'selectSql' }, { id: 'copyName' }, null, write('import'), write('editStructure'), write('maintenance')];
    case 'view':
      return [{ id: 'viewData' }, { id: 'selectSql' }, { id: 'copyName' }, null, edit];
    case 'trigger':
      return [{ id: 'viewTable' }, { id: 'copyName' }, null, edit, remove];
    case 'sequence':
      return [{ id: 'openSql' }, { id: 'copyName' }, null, write('sequenceNext'), write('sequenceReset', { danger: true }), edit];
    case 'function':
    case 'procedure':
      return [{ id: 'openSql' }, { id: 'copyName' }, null, edit, remove];
    case 'database':
      return [{ id: 'openEditor' }, { id: 'backup' }, { id: 'refresh', disabled: !open }, null, { id: 'close', disabled: !open || current }];
    default:
      return [];
  }
}

// Databases shown under a connected connection. `sessions` are the open connections, whose ids
// tell which databases are already open.
export function explorerDatabases(databases = [], sessions = [], selectedId = null) {
  const open = new Set(sessions.filter((session) => session.state === 'connected').map((session) => session.id));
  return databases.map((database) => ({
    name: database.name,
    sessionId: database.session_id,
    current: database.current,
    open: open.has(database.session_id),
    selected: database.session_id === selectedId,
  }));
}
