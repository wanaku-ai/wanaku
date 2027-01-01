import { createHashRouter } from 'react-router-dom';
import App from './App';
import { ErrorPage } from './Pages/Error';
import { Links } from './router/links.models';
import { PluginMount } from './plugins/PluginMount';
import ErrorBoundary from './components/ErrorBoundary';
import type { Disposable } from './plugins/types';

interface PluginPage {
  route: string;
  mount: (container: HTMLElement) => void | Disposable;
  pluginId: string;
}

export function buildRouter(pluginPages: PluginPage[]) {
  const pluginRoutes = pluginPages.map(({ route, mount, pluginId }) => ({
    path: route.replace(/^\//, ''),
    element: (
      <ErrorBoundary key={route}>
        <PluginMount mount={mount} pluginId={pluginId} />
      </ErrorBoundary>
    ),
  }));

  return createHashRouter([
    {
      path: Links.Home,
      element: <App />,
      errorElement: <ErrorPage />,
      children: [
        {
          index: true,
          lazy: async () => import('./Pages/Dashboard'),
        },
        {
          path: Links.Tools,
          lazy: async () => import('./Pages/Tools'),
        },
        {
          path: Links.Resources,
          lazy: async () => import('./Pages/Resources'),
        },
        {
          path: Links.Prompts,
          lazy: async () => import('./Pages/Prompts'),
        },
        {
          path: Links.Namespaces,
          lazy: async () => import('./Pages/Namespaces'),
        },
        {
          path: Links.Forwards,
          lazy: async () => import('./Pages/Forwards'),
        },
        {
          path: Links.A2aAgents,
          lazy: async () => import('./Pages/A2aAgents'),
        },
        {
          path: Links.Bindings,
          lazy: async () => import('./Pages/Bindings'),
        },
        {
          path: Links.Evaluators,
          lazy: async () => import('./Pages/Evaluators'),
        },
        {
          path: Links.EvaluatorDetail,
          lazy: async () => import('./Pages/Evaluators/EvaluatorDetailPage'),
        },
        {
          path: Links.ActionPolicies,
          lazy: async () => import('./Pages/ActionPolicies'),
        },
        {
          path: Links.PolicySimulation,
          lazy: async () => import('./Pages/PolicySimulation'),
        },
        {
          path: Links.Audit,
          lazy: async () => import('./Pages/Audit'),
        },
        {
          path: Links.PluginCatalog,
          lazy: async () => import('./Pages/PluginCatalog'),
        },
        {
          path: Links.Plugins,
          lazy: async () => import('./Pages/Plugins'),
        },
        {
          path: Links.Downloads,
          lazy: async () => import('./Pages/Downloads'),
        },
        ...pluginRoutes,
      ],
    },
  ]);
}
