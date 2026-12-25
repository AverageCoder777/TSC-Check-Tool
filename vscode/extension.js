'use strict';
const vscode = require('vscode');
const { check } = require('./check');

exports.activate = context => {
    const diagnostics = vscode.languages.createDiagnosticCollection('TSC SERZ');
    const timers = new Map();
    const fixes = new Map();
    const quickFix = vscode.CodeActionKind.QuickFix;
    const provider = vscode.languages.registerCodeActionsProvider('xml', {
        provideCodeActions(doc, range) {
            const snapshot = fixes.get(doc);
            if (!snapshot || snapshot.version !== doc.version) return [];
            const selected = snapshot.items.find(item => item.diagnostic.range.intersection(range));
            if (!selected) return [];
            function action(title, items) {
                const fix = new vscode.CodeAction(title, quickFix);
                fix.diagnostics = [selected.diagnostic];
                fix.edit = new vscode.WorkspaceEdit();
                for (const item of items) {
                    fix.edit.replace(doc.uri, item.diagnostic.range, item.replacement);
                }
                return fix;
            }
            const single = action('Назначить уникальный d:id ' + selected.replacement, [selected]);
            single.isPreferred = true;
            return [single, action('Исправить все повторы d:id в файле, оставив первые вхождения',
                snapshot.items.filter(item => !item.first))];
        }
    }, { providedCodeActionKinds: [quickFix] });
    function close(doc) {
        clearTimeout(timers.get(doc));
        timers.delete(doc);
        fixes.delete(doc);
        diagnostics.delete(doc.uri);
    }
    function schedule(doc) {
        if (doc.languageId !== 'xml') return;
        clearTimeout(timers.get(doc));
        timers.set(doc, setTimeout(() => {
            timers.delete(doc);
            if (doc.isClosed) return;
            const span = ([a, b]) => new vscode.Range(doc.positionAt(a), doc.positionAt(b));
            const items = [];
            const warnings = check(doc.getText()).map(({ range, related, message, replacement, first }) => {
                const d = new vscode.Diagnostic(span(range), message, vscode.DiagnosticSeverity.Warning);
                d.source = 'TSC SERZ';
                if (replacement) items.push({ diagnostic: d, replacement, first });
                if (related) d.relatedInformation = [new vscode.DiagnosticRelatedInformation(
                    new vscode.Location(doc.uri, span(related)), 'Связанный d:id')];
                return d;
            });
            fixes.set(doc, { version: doc.version, items });
            diagnostics.set(doc.uri, warnings);
        }, 300));
    }
    context.subscriptions.push(diagnostics, provider,
        vscode.workspace.onDidOpenTextDocument(schedule),
        vscode.workspace.onDidChangeTextDocument(e => schedule(e.document)),
        vscode.workspace.onDidCloseTextDocument(close),
        { dispose() { for (const timer of timers.values()) clearTimeout(timer); } });
    vscode.workspace.textDocuments.forEach(schedule);
};
