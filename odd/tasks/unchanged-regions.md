# Fold unchanged regions in text comparisons
Base: 246daa642626ca5d67ef4665681703cd6a0ebdd4. Local slices: T1 settings and model, T2 editor, T3 integration. Forecast: 1,200 authored lines. Delivery: ask-on-risk.

## Specs
S1. “activar/desactivar por defecto el collapse de regiones” and “controlar el número de líneas de previsualización alrededor de regiones del diff con cambios.” “Ambos controles los pondria en los settings de meld”. Default off, 3 context lines per side (0–100), also for manual folding.
S2. “colapsar/ampliar secciones del diff que no tengan cambios.” Synchronize two or three panes. Fold only shared unchanged runs. Keep context at changes, including file edges. Merge overlapping contexts. Never fold fewer than three lines or identical files. Preserve manual expansions when recalculating where possible.
S3. “en el glutter el control por sección individual.” Show fold indicators in each pane, a clickable bar with the hidden line count, and progressive reveal of five lines from either edge. Keep line numbers and the visual anchor stable.
S4. “poner controles en la vista de editor para poder colapsar/expandir todos”. Include configurable shortcut actions and temporary context adjustment. Affect only the current tab.
S5. Fold the view, not the document. Preserve editing, selection, cursor, undo/redo, merge, maps and synchronized scrolling. Reveal search hits and new changes. Keep navigation accurate.

## Tasks
- T1 | S1–S2 | workers: settings and synchronized fold model | done | settings 7ad1fba (118 lines, medium, not due: under_budget; 71 config and 28 preferences tests passed); model da1714e (340 lines; combined medium, not due: under_budget; 70 filediff tests passed; hook formatting corrected)
- T2 | S3,S5 | worker: project editor rows and interactions | done | b572882 + 2035367 (632 lines; high, high_risk, approved review-7d42cd2d114f5abb; 86 passed, 5 ignored; isolated Rust manifest unavailable, project tests passed)
- T3 | S1–S5 | worker: connect tabs, commands, maps, search, editing and documentation | in progress | commit pending

## Log
L1. quiero implementar en el glutter de la vista de comparación de texto la posibilidad de colapsar/ampliar secciones del diff que no tengan cambios. La experiencia que busco es similar a como ya lo hacen otros editores de diff como vscode, idea, etc. Sí que me gustaría tener la posibilidad de configurar los defaults para:

1. activar/desactivar por defecto el collapse de regiones
3. controlar el número de líneas de previsualización alrededor de regiones del diff con cambios. Esto no suelen tenerlo otros editores de diff y me parece interesante.
4. Ambos controles los pondria en los settings de meld

Por otro poner controles en la vista de editor para poder colapsar/expandir todos y en el glutter el control por sección individual.

Te encaja? cambiarías/añadirías algo para mejorarlo?

L2. maravilla! Me encanta todo y muy bien mejorado de mi primera propuesta. Vamos a hacerlo
