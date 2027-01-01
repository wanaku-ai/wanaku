import { BasePage } from './base.page';

export class PluginsPage extends BasePage {
  async goto() {
    await this.navigateTo('/plugins-admin');
  }

  configureButton(name: string) {
    return this.rowWithText(name).getByRole('button', { name: 'Configure' });
  }
}
