import test from 'node:test';
import assert from 'node:assert/strict';
import { folderPaths, folderTree } from '../dist/connection-folders.js';

const folders = [
  { id: 'prod', name: 'Production', parent_id: 'acme' },
  { id: 'internal', name: 'internal', parent_id: null },
  { id: 'clients', name: 'Clients', parent_id: null },
  { id: 'acme', name: 'Acme', parent_id: 'clients' },
];

test('folders nest at any depth, sorted by name, and count what is below them', () => {
  const tree = folderTree(folders, [
    { id: 'b', folder_id: 'prod' }, { id: 'a', folder_id: 'prod' }, { id: 'c', folder_id: 'clients' }, { id: 'd', folder_id: null },
  ]);
  assert.deepEqual(tree.folders.map((node) => node.folder.id), ['clients', 'internal']);
  const [clients, internal] = tree.folders;
  assert.equal(clients.total, 3);
  assert.equal(internal.total, 0);
  assert.deepEqual(clients.folders[0].folders[0].connections.map((item) => item.id), ['b', 'a']);
  assert.deepEqual(tree.connections.map((item) => item.id), ['d']);
});

test('a connection in an unknown folder stays visible at the top level', () => {
  assert.deepEqual(folderTree([], [{ id: 'a', folder_id: 'gone' }]).connections.map((item) => item.id), ['a']);
});

test('paths name every level and can leave out a folder with its subfolders', () => {
  assert.deepEqual(folderPaths(folders).map((item) => item.path), ['Clients', 'Clients / Acme', 'Clients / Acme / Production', 'internal']);
  assert.deepEqual(folderPaths(folders, 'acme').map((item) => item.id), ['clients', 'internal']);
});
