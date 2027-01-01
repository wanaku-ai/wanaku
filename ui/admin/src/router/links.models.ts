export const enum Links {
  Home = '/', // Dashboard
  Tools = '/tools',
  Resources = '/resources',
  Prompts = '/prompts',

  Namespaces = '/namespaces',
  Forwards = '/forwards',
  A2aAgents = '/a2a-agents',
  Bindings = '/bindings',
  Evaluators = '/evaluators',
  EvaluatorDetail = '/evaluators/:name',
  Audit = '/audit',
  ActionPolicies = '/action-policies',
  PolicySimulation = '/policy-simulation',
  Plugins = '/plugins-admin',
  PluginCatalog = '/plugin-catalog',
  Downloads = '/downloads',
}

/** The detail page of one evaluator. An evaluator name can contain any character. */
export const evaluatorDetailPath = (name: string) =>
  `${Links.Evaluators}/${encodeURIComponent(name)}`;

/** The Audit page with the details of one event open. */
export const auditEventPath = (eventId: string) =>
  `${Links.Audit}?event=${encodeURIComponent(eventId)}`;

export const enum ExternalLinks {
  Home = 'https://wanaku.ai',
  GitHub = 'https://github.com/wanaku-ai/wanaku',
  EvaluatorTroubleshooting = 'https://github.com/wanaku-ai/wanaku/blob/main/docs/operate/troubleshooting.md#evaluators',
  // oauth2-proxy clears its session cookie, then sends the user back to the admin UI login.
  Logout = '/oauth2/sign_out?rd=%2Fadmin%2F',
}
