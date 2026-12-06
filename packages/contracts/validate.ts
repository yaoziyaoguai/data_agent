import { Ajv2020, type ValidateFunction } from 'ajv/dist/2020.js';
import { fullFormats } from 'ajv-formats/dist/formats.js';
import schema from './schema.json' with { type: 'json' };

const ajv = new Ajv2020({ strict: false, allErrors: true });
ajv.addFormat('date-time', fullFormats['date-time']);
// 单次注册根 schema 并按需编译具体定义，避免在浏览器首屏与 Bridge 启动时同步编译全部 $defs。
const rootId = 'data-agent-contracts';
ajv.addSchema({
  ...schema,
  $id: rootId,
  properties: undefined,
  required: undefined,
  type: undefined,
  additionalProperties: undefined,
});
const knownDefs = new Set(Object.keys(schema.$defs));
const validators = new Map<string, ValidateFunction>();

export function validateContract(name: string, value: unknown): void {
  if (!knownDefs.has(name)) throw new Error('invalid_input: ' + name);
  let validator = validators.get(name);
  if (!validator) {
    validator = ajv.getSchema(`${rootId}#/$defs/${name}`);
    if (!validator) throw new Error('invalid_input: ' + name);
    validators.set(name, validator);
  }
  if (!validator(value)) throw new Error('invalid_input: ' + name);
}
export function decodeContract<T>(name:string,value:unknown):T {validateContract(name,value);return value as T;}
