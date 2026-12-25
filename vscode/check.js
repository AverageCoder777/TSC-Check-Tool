'use strict';
const fs = require('node:fs');
const path = require('node:path');
const sax = require('sax');
const delta = 'http://www.kuju.com/TnT/2003/Delta';
const rulesDir = fs.existsSync(path.join(__dirname, 'variants.txt'))
    ? __dirname : path.join(__dirname, '../src/common/serz');
const rows = file => fs.readFileSync(path.join(rulesDir, file), 'utf8')
    .trim().split(/\r?\n/).map(line => line.split(/\s+/));
const variants = new Map(rows('variants.txt').map(([parent, name, hint]) =>
    [parent + '/' + name, hint]));
const grammar = rows('structure.txt');
const sequences = new Map(grammar.filter(([, mode]) => mode === 'seq')
    .map(([name, , ...fields]) => [name, fields.map(f => f.split('=')[0])]));
const componentOwners = new Set(grammar.filter(([, , ...fields]) =>
    fields.some(f => f.endsWith('Component=node?'))).map(([name]) => name));
const wrappers = new Set(grammar.map(([name]) => name).filter(n => n.endsWith('Component') && n.includes('/')));

function check(text) {
    if (!text.includes(delta)) return [];
    const issues = [], stack = [], ids = new Map(), refs = [];
    const parser = sax.parser(true, { xmlns: true, strictEntities: true });
    function record(value, range, ref) {
        const n = Number(value);
        if (!/^[+-]?\d+$/.test(value) || n < -2147483648 || n > 4294967295) {
            issues.push({ range, message: 'Некорректный ' + (ref ? 'ref' : 'd:id') + '. Проверьте целое 32-битное значение.' });
            return;
        }
        const id = n >>> 0;
        if (!id) return;
        if (ref) refs.push({ id, range });
        else {
            if (!ids.has(id)) ids.set(id, []);
            ids.get(id).push(range);
        }
    }

    parser.onopentag = tag => {
        const start = parser.startTagPosition - 1, end = parser.position;
        const name = tag.name, range = [start + 1, start + 1 + name.length];
        const parent = stack.at(-1);
        let ref = false;
        for (const attr of Object.values(tag.attributes)) {
            if (attr.uri !== delta) continue;
            if (attr.local === 'id') {
                // Use the source spelling for UTF-16 offsets, the parsed value for identity.
                const attributes = /([^\s=]+)\s*=\s*(["'])(.*?)\2/gs;
                for (const m of text.slice(start + name.length + 1, end).matchAll(attributes)) {
                    if (m[1] !== attr.name) continue;
                    const last = start + name.length + 1 + m.index + m[0].length - 1;
                    record(attr.value, m[3] ? [last - m[3].length, last] : range, false);
                    break;
                }
            }
            if (attr.local === 'type') {
                ref = attr.value === 'ref';
                if (attr.value === 'cDeltaString' && (name === 'InterfaceElements' ||
                    (name === 'Element' && parent?.name === 'cHcRMatrix4x4'))) {
                    issues.push({ range, message: 'Список записан как строка. Проверьте содержимое.' });
                }
            }
        }
        if (parent) {
            const hint = variants.get(parent.name + '/' + name);
            parent.hasChild = true;
            if (hint === 'repeat' || componentOwners.has(parent.name)) {
                if (parent.seen.has(name)) issues.push({ range, message: 'Повторный элемент ' + name + '. Сравните содержимое.' });
                parent.seen.add(name);
            } else if (hint) {
                issues.push({ range, message: 'Вариант написания ' + name + '. Сравните с ' + hint + ' в исходном дополнении перед заменой.' });
            }
            const index = sequences.get(parent.name)?.indexOf(name) ?? -1;
            if (index >= 0) {
                if (index < parent.last) issues.push({ range, message: 'Необычный порядок элементов в ' + parent.name });
                parent.last = index;
            }
        }
        stack.push({ name, range, end, ref, value: '', seen: new Set(), last: -1 });
    };
    parser.ontext = parser.oncdata = value => {
        if (stack.at(-1)?.ref) stack.at(-1).value += value;
    };
    parser.onclosetag = () => {
        const item = stack.pop();
        const owner = stack.at(-1);
        if (owner && !item?.hasChild && wrappers.has(owner.name + '/' + item?.name)) {
            issues.push({ range: item.range, message: 'Пустой компонент ' + item.name + '. Проверьте вложенные данные и другие копии.' });
        }
        if (!item?.ref) return;
        const raw = text.slice(item.end, parser.startTagPosition - 1);
        const first = item.end + raw.length - raw.trimStart().length;
        record(item.value.trim(), raw.trim() ? [first, first + raw.trim().length] : item.range, true);
    };
    // Do not infer missing targets while a start/end tag is being edited.
    let complete = true, canRenumber = true;
    parser.onerror = error => {
        complete = false;
        // SERZ repair drafts can contain swapped closing tags. SAX still reads
        // all attributes in this case. Other errors may hide IDs or references.
        if (!/^(Unexpected close tag|Unmatched closing tag:)/.test(error.message)) {
            canRenumber = false;
        }
        parser.resume();
    };
    parser.write(text).close();
    // Reserve missing targets too, so a new ID cannot capture an external ref.
    const targetsInUse = new Set(refs.map(ref => ref.id));
    let next = 1;
    function allocate() {
        while (ids.has(next) || targetsInUse.has(next)) next++;
        return String(next++);
    }
    for (const [id, occurrences] of ids) {
        if (occurrences.length < 2) continue;
        occurrences.forEach((range, i) => issues.push({
            range, related: occurrences[(i + 1) % occurrences.length],
            replacement: canRenumber ? allocate() : undefined, first: i === 0,
            message: 'Повтор d:id ' + id + ' (' + occurrences.length + '). Задайте уникальный ID копии и проверьте ссылки ref.'
        }));
    }
    for (const { id, range } of refs) {
        const targets = ids.get(id);
        if (!targets && complete) issues.push({ range, message: 'Для ref ' + id + ' нет d:id в этом файле. Проверьте внешние ссылки.' });
        if (targets?.length > 1) issues.push({ range, related: targets[0], message: 'Неоднозначная ссылка ref на повторяющийся d:id ' + id });
    }
    return issues;
}
module.exports = { check };
