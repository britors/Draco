// Turns the JSON of `EXPLAIN (FORMAT JSON)` into the rows of a tree. Costs are the planner's
// estimates, in its own unit: nothing here was executed or timed.
const EXPENSIVE_SHARE = 0.3;
const NOTABLE_SHARE = 0.1;

const CONDITIONS = [
  'Index Cond', 'Recheck Cond', 'Hash Cond', 'Merge Cond', 'Join Filter', 'Filter', 'One-Time Filter',
  'Sort Key', 'Group Key',
];

function target(node) {
  const relation = node['Relation Name'] || node['CTE Name'] || node['Function Name'];
  const name = relation && node.Schema ? `${node.Schema}.${relation}` : relation;
  const alias = node.Alias && node.Alias !== relation ? node.Alias : '';
  return [name && alias ? `${name} (${alias})` : name || alias, node['Index Name']].filter(Boolean).join(' · ');
}

function nodeName(node) {
  const join = node['Join Type'] && node['Join Type'] !== 'Inner' ? ` ${node['Join Type']}` : '';
  const strategy = node.Strategy === 'Hashed' ? 'Hash ' : node.Strategy === 'Sorted' ? 'Group ' : '';
  const operation = node['Node Type'] === 'ModifyTable' ? node.Operation : '';
  return `${node['Parallel Aware'] ? 'Parallel ' : ''}${operation || strategy + node['Node Type']}${join}`;
}

// `null` when there is no plan to show. A step's own cost is what it adds to its children's. Under
// a step that stops early, such as `Limit`, the children count only for the part it will read.
export function explainTree(value) {
  const root = (Array.isArray(value) ? value[0] : value)?.Plan;
  if (!root || typeof root !== 'object') return null;
  const rows = [];
  const visit = (node, depth, scale) => {
    const children = Array.isArray(node.Plans) ? node.Plans : [];
    const total = Number(node['Total Cost']) || 0;
    const below = children.reduce((sum, child) => sum + (Number(child['Total Cost']) || 0), 0);
    rows.push({
      depth,
      name: nodeName(node),
      target: target(node),
      role: node['Subplan Name'] || '',
      cost: total,
      ownCost: Math.max(0, total - below) * scale,
      rows: Number(node['Plan Rows']) || 0,
      conditions: CONDITIONS.filter((key) => node[key] !== undefined)
        .map((key) => ({ label: key, text: Array.isArray(node[key]) ? node[key].join(', ') : String(node[key]) })),
    });
    const childScale = below > total ? scale * (total / below) : scale;
    for (const child of children) visit(child, depth + 1, childScale);
  };
  visit(root, 0, 1);
  const sum = rows.reduce((all, row) => all + row.ownCost, 0);
  for (const row of rows) {
    row.share = sum ? row.ownCost / sum : 0;
    row.weight = rows.length > 1 && row.share >= EXPENSIVE_SHARE ? 'expensive' : rows.length > 1 && row.share >= NOTABLE_SHARE ? 'notable' : '';
  }
  return rows;
}
