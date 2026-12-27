// Arranges the saved connections in their nested folders. Connections keep the order they come in;
// one whose folder is unknown is listed at the top level, never hidden.
export function folderTree(folders, connections) {
  const nodes = new Map(folders.map((folder) => [folder.id, { folder, folders: [], connections: [], total: 0 }]));
  const root = { folder: null, folders: [], connections: [], total: 0 };
  for (const node of nodes.values()) (nodes.get(node.folder.parent_id) || root).folders.push(node);
  for (const connection of connections) (nodes.get(connection.folder_id) || root).connections.push(connection);
  const finish = (node) => {
    node.folders.sort((left, right) => left.folder.name.localeCompare(right.folder.name, undefined, { numeric: true, sensitivity: 'base' }));
    node.total = node.folders.reduce((total, child) => total + finish(child), node.connections.length);
    return node.total;
  };
  finish(root);
  return root;
}

// Every folder in tree order as `{ id, path }`, e.g. "Clients / Acme". `without` leaves out a folder
// and its subfolders, which are not valid destinations for that folder.
export function folderPaths(folders, without = null) {
  const paths = [];
  const visit = (node, prefix) => {
    for (const child of node.folders) {
      if (child.folder.id === without) continue;
      const path = prefix ? `${prefix} / ${child.folder.name}` : child.folder.name;
      paths.push({ id: child.folder.id, path });
      visit(child, path);
    }
  };
  visit(folderTree(folders, []), '');
  return paths;
}
