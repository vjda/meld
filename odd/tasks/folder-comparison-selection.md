# Folder comparison selection
Branch: vjda/diff-folder-improvements
Scope: Folder comparison UI and macOS Option text entry.

## Specs
S1. “si pulso Enter me colapsa la carpeta en lugar de abrir la comparación de carpetas” → “Compare Selected — compara archivos o carpetas con Enter.”
S2. “Quiero poder comparar archivos con nombres distintos en cada lado cuando no coinciden sus nombres.” “Cmd/Ctrl + clic — permite seleccionar un archivo diferente en el otro panel.”
S3. “Eliminar Compare Subfolders, por redundante.” “Eliminar las dos acciones de Marked File si la nueva selección cubre tus necesidades.”
S4. “Priorizar la escritura en el editor (recomendado)” — “En macOS, insertar el carácter que genera ⌥ o ⌥ + Mayús en un editor editable, incluso con los atajos de pestañas activos. Mantener los atajos fuera del editor.” “No puedo escribir en mi teclado es-es en mac los caracteres @|#¢... es decir, tecla alt+1, alt+2...”

## Tasks
- T1 [done] S1–S3 | worker | f86ecd9
- T2 [done] S4 | worker | 46508c0

## Log
L1. En la captura te explico varias mejoras para la vista de diff de carpetas.
L2. antes de seleccionar una opción, quiero entender bien para qué sirve Marked File. Sirve solo para justo lo que quiero hacer? comparar archivos que no se llaman igual o tiene otros usos también?
L3. vale, pues lo que quiero es mejorar ese workflow porque lo del marked file ni sabía que funcionaba así lo cual me indica que no es una buena UX que digamos. Justo tu recomendación. Sí señor.

Por otro lado otra cosa que quiero que revisemos. No puedo escribir en mi teclado es-es en mac los caracteres @|#¢... es decir, tecla alt+1, alt+2... por lo que sea algo lo está capturando y no escribe en el editor. He mirado los atajos de teclado y desactivado aquellos con alt+num (1, 2, 3... 9) para cambiar de pestaña y sigue sin funcionar.
L4. Priorizar la escritura en el editor (recomendado)

L5. Darwin: the Option event test failed before the fix. All 19 text pane tests passed after it. No physical keyboard test.

L6. The verifier found a three-pane regression. The new test reproduced it. All 317 application tests passed after the fix. Review approved. Follow-ups: mixed selections skip folders; archive limits need documentation.
L7. Workspace tests stopped on a temporary path alias, then on a case-sensitive filesystem assumption in meld-files. The local volume treats README.md and readme.md as the same file.
