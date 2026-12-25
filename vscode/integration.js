const vscode = require('vscode');
const assert = require('node:assert/strict');
exports.run = async () => {
    const doc = await vscode.workspace.openTextDocument({language:'xml', content:'<Root xmlns:d="http://www.kuju.com/TnT/2003/Delta"><A d:id="7"/><B d:id="7"/><C d:id="7"/><L d:type="ref">7</L></Root>'});
    const diagnostics = () => vscode.languages.getDiagnostics(doc.uri).filter(d => d.source === 'TSC SERZ');
    async function waitFor(n) {
        for(let i=0; i<80 && diagnostics().length!==n; i++) await new Promise(resolve=>setTimeout(resolve,100));
        assert.equal(diagnostics().length,n);
    }
    async function actions() {
        return vscode.commands.executeCommand('vscode.executeCodeActionProvider',doc.uri,diagnostics()[1].range,'quickfix');
    }
    await waitFor(4);
    assert.ok(diagnostics().every(d=>d.severity===vscode.DiagnosticSeverity.Warning && doc.getText(d.range)==='7' && d.relatedInformation.length));
    const one = (await actions()).find(a=>a.title.startsWith('Назначить'));
    assert.ok(await vscode.workspace.applyEdit(one.edit));
    await waitFor(3);
    assert.ok(doc.getText().includes('<A d:id="7"/><B d:id="2"/><C d:id="7"/>'));
    const all = (await actions()).find(a=>a.title.startsWith('Исправить все'));
    assert.ok(await vscode.workspace.applyEdit(all.edit));
    await waitFor(0);
    assert.ok(doc.getText().includes('<A d:id="7"/><B d:id="2"/><C d:id="3"/><L d:type="ref">7</L>'));
    console.log('TSC quick fixes OK');
};
