import { block, pass } from 'wanaku:evaluator/response';

export function evaluate(ctx) {
  const result = JSON.parse(ctx.llmResult);
  if (result.allow === true) {
    pass();
    return;
  }
  block(`Patronus classification: ${result.label}`);
}
