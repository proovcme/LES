// Search, sheet provenance, and saved DWG tables share these transport fields.
const objectFields = [
  'handle', 'type', 'layer', 'ownerBlockRecordSoftId', 'name', 'tag', 'blockHeader',
  'layoutName', 'viewScale', 'rowCount', 'columnCount', 'blockRecordHandle',
  'insertionPoint', 'startPoint', 'endPoint', 'isVisible', 'rotation', 'textHeight',
];
const textFields = ['text', 'startPoint', 'textHeight', 'rotation'];
const savedEntityTypes = new Set(['INSERT', 'MINSERT', 'ATTRIB', 'ATTDEF', 'DIMENSION']);

function pick(record, keys) {
  const result = {};
  for (const key of keys) {
    if (record && Object.hasOwn(record, key)) result[key] = record[key];
  }
  return result;
}

function projectedText(text) {
  return text && typeof text === 'object' ? pick(text, textFields) : text;
}

function element(record) {
  const result = pick(record, objectFields);
  if (Object.hasOwn(record, 'text')) result.text = projectedText(record.text);
  if (Array.isArray(record.attribs)) {
    result.attribs = record.attribs.map(attribute => ({
      ...pick(attribute, ['tag', 'handle']), text: projectedText(attribute?.text),
    }));
  }
  if (record.type === 'ACAD_TABLE' && Array.isArray(record.cells)) {
    result.cells = record.cells.map(cell => pick(cell, ['text', 'mergedValue']));
  }
  return result;
}

export function projectDwgSearchFields(sections, gridLineLimit = Infinity) {
  const lineLimit = Number.isSafeInteger(gridLineLimit) && gridLineLimit > 0 ? gridLineLimit : Infinity;
  const tableOwners = new Set(sections.layouts.map(layout => layout.paperSpaceTableId));
  for (const block of sections.blocks) {
    if (typeof block.name === 'string' && block.name.startsWith('*T')) {
      tableOwners.add(block.handle);
    }
  }
  tableOwners.delete(undefined);
  tableOwners.delete(null);
  const tableLines = new Map();
  const elements = [];
  for (const record of sections.elements) {
    const hasSavedText = [record.text, record.text?.text, record.name, record.layoutName]
      .some(value => typeof value === 'string' && value.length > 0);
    // Rust creates search records from saved fields. Geometry-only lines
    // can additionally locate table cells in a layout or its table block.
    const owner = record.ownerBlockRecordSoftId;
    let tableGeometry = tableOwners.has(owner) && record.type === 'ACAD_TABLE';
    if (tableOwners.has(owner) && record.type === 'LINE' && record.isVisible !== false) {
      const count = tableLines.get(owner) ?? 0;
      // Keep one extra line so Rust still detects an over-budget grid.
      if (count <= lineLimit) {
        tableLines.set(owner, count + 1);
        tableGeometry = true;
      }
    }
    if (hasSavedText || Array.isArray(record.attribs) || savedEntityTypes.has(record.type)
        || tableGeometry) {
      elements.push(element(record));
    }
  }
  return {
    elements,
    layers: sections.layers.map(layer => pick(layer, [
      ...objectFields, 'colorIndex', 'colorName', 'lineType', 'lineweight',
      'frozen', 'off', 'locked', 'plotFlag', 'transparency',
    ])),
    blocks: sections.blocks.map(block => pick(block, [...objectFields, 'layout'])),
    layouts: sections.layouts.map(layout => pick(layout, [...objectFields, 'paperSpaceTableId', 'tabOrder'])),
  };
}
