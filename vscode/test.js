const { test } = require('node:test');
const assert = require('node:assert/strict');
const { check } = require('./check');
const xml = body => '<Root xmlns:d="http://www.kuju.com/TnT/2003/Delta">' + body + '</Root>';

test('all duplicate locations, alias prefixes, signed IDs and references', () => {
    const source = xml('🚂\r\n<A d:id = "-1"/><B xmlns:q="http://www.kuju.com/TnT/2003/Delta" q:id=\'4294967295\'/><L d:type="ref"> -1 </L>');
    const result = check(source);
    assert.deepEqual(result.map(d => source.slice(...d.range)), ['-1', '4294967295', '-1']);
    assert.ok(result.every(d => d.related));
});
test('ignore zero, comments, CDATA, unrelated XML and resolved forward links', () => {
    assert.deepEqual(check(xml('<A d:id="0"/><B d:id="0"/><!-- <B d:id="1"/> --><![CDATA[<A d:id="1"/>]]><L d:type="ref">1</L><A d:id="1"/>')), []);
    assert.deepEqual(check('<A xmlns:d="urn:d" d:id="5"><B d:id="5"/></A>'), []);
});
test('missing and invalid links and IDs', () => {
    assert.equal(check(xml('<A d:id="4294967296"/><B d:id="x"/><L d:type="ref">9</L>')).length, 3);
    assert.deepEqual(check(xml('<L d:type="ref">9</L>') + '<'), []);
});
test('variants are scoped to their parent and repetitions to siblings', () => {
    const button = '<cControlContainerBlueprint-cInteriorPushButton><AutoRelease/><AutoRelease/></cControlContainerBlueprint-cInteriorPushButton>';
    assert.equal(check(xml(button + button + '<cEngineComponentBlueprint><DriverPNSEent/></cEngineComponentBlueprint><DriverPNSEent/>')).length, 3);
});
test('empty component copies stay visible and ordinary lists are repeatable', () => {
    const source = xml('<cSceneryBlueprint><ContainerComponent/><ContainerComponent><cEntityContainerBlueprint><Children/></cEntityContainerBlueprint></ContainerComponent></cSceneryBlueprint>');
    assert.equal(check(source).length, 2);
    assert.deepEqual(check(xml('<InterfaceElements><cControlContainerBlueprint-cHudElement/><cControlContainerBlueprint-cHudElement/></InterfaceElements>')), []);
});
test('bulk fixes keep first occurrences and reserve forward IDs and external references', () => {
    let source = xml('<A d:id="-1"/><B d:id="7"/><C d:id="4294967295"/><D d:id="7"/><E d:id="7"/><F d:id="1"/><L d:type="ref">2</L>');
    const edits = check(source).filter(d => d.replacement && !d.first);
    assert.equal(edits.length, 3);
    for (const {range:[a,b], replacement} of edits.sort((x,y) => y.range[0]-x.range[0])) {
        source = source.slice(0,a) + replacement + source.slice(b);
    }
    assert.ok(source.includes('<A d:id="-1"/><B d:id="7"/>'));
    assert.equal(check(source).length, 1);
    assert.match(check(source)[0].message, /ref 2/);
});
test('incomplete XML cannot offer a partial renumbering', () => {
    const issues = check(xml('<A d:id="1"/><B d:id="1"/>') + '<');
    assert.ok(issues.every(d => !d.replacement));
});
test('swapped SERZ closing tags allow fixes and reserve IDs after the damage', () => {
    const source = xml('<Container><Children><A d:id="7"/><B d:id="7"/></Container></Children><C d:id="1"/><L d:type="ref">2</L>');
    const fixes = check(source).filter(d => d.replacement);
    assert.deepEqual(fixes.map(d => d.replacement), ['3', '4']);
    assert.ok(fixes.every(d => source.slice(...d.range) === '7'));
});
