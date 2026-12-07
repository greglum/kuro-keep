import type { PromptVariable } from '../lib/types.ts';

export function initialPromptVars(variables: readonly PromptVariable[]): Record<string, string> {
  return Object.fromEntries(variables.map((v) => [v.name, v.default ?? '']));
}

export function promptVarValue(variable: PromptVariable, vars: Readonly<Record<string, string>>): string {
  return Object.hasOwn(vars, variable.name) ? (vars[variable.name] ?? '') : (variable.default ?? '');
}

export function setPromptVar(
  prev: Readonly<Record<string, string>>,
  name: string,
  value: string,
): Record<string, string> {
  return Object.fromEntries([...Object.entries(prev), [name, value]]);
}

export function buildPromptPickerVariables(
  variables: readonly PromptVariable[],
  vars: Readonly<Record<string, string>>,
): Record<string, string> {
  const entries: Array<[string, string]> = [];
  for (const v of variables) {
    const val = promptVarValue(v, vars);
    // Let the server apply defaults and report missing required variables.
    if (val !== '') entries.push([v.name, val]);
  }
  return Object.fromEntries(entries);
}
