# TSC SERZ для VS Code

Расширение проверяет открытые XML с пространством имён Delta через 300 мс после правки. Предупреждения TSC SERZ видны в панели «Проблемы» (Ctrl+Shift+M). У повторных ID есть переход к следующему совпадению. Нулевые ID и ссылки пропускаются. Ссылки на внешние объекты могут не иметь цели в этом документе. ID и теги автоматически не меняются.

Расширение дополняет Red Hat XML. Проверка структуры XSD подключается через xml-model при открытии Blueprint из TSC Check Tool. Окончательная проверка перед записью BIN остаётся в приложении. В частности, оно сравнивает содержимое повторяющихся компонентов и отклоняет конфликтующие заполненные копии.

Правила берутся из src/common/serz при упаковке. В variants.txt задаются родитель, поле и вариант для сравнения либо repeat для редких повторов. Написания Mulitplier и Precent встречаются в реальных данных, поэтому сначала сверяйте их с оригиналом.

## Исправление повторов

Поставьте курсор на подчёркнутый номер и нажмите Ctrl+. Можно назначить новый ID выбранному элементу или исправить все повторы в документе. Во втором случае первое вхождение каждого номера останется прежним. Генератор пропускает ноль и номера, занятые ID или ссылками ref. Ссылки не меняются. Проверьте, на какую копию они должны указывать.

Если при закрытии файла TSC Check Tool обнаружит новые повторы, «Игнорировать и применить» сохранит текущие изменения в бинарный файл с резервной копией. Выбор действует один раз. «Оставить только XML» сохраняет исходный бинарный файл без изменений.

## Сборка из корня проекта

    npm ci --prefix vscode --ignore-scripts
    npm test --prefix vscode
    python vscode/package.py
    code --install-extension target/tsc-serz.vsix

После изменения таблиц пересоберите приложение и расширение. При публикации новой версии обновите версию пакета. Для проверки в отдельном профиле VS Code используйте аргументы --extensionDevelopmentPath с абсолютным путём к папке vscode и --extensionTestsPath с абсолютным путём к vscode/integration.js.

## Документация Train Simulator

- [Вложенные объекты контейнера](https://www.christrains.com/tscdevdocs/reference-manual/blueprint-editor/engine-blueprints/container-component.html)
- [Кнопки и Auto Release](https://christrains.com/tscdevdocs/reference-manual/blueprint-editor/cab-control-blueprints/control-blueprint/interface-element/interior-push-button.html)
- [Рычаги с несколькими ссылками](https://christrains.com/tscdevdocs/reference-manual/blueprint-editor/cab-control-blueprints/control-blueprint/interface-element/interior-multi-ref-lever.html)
