import { t } from "nsh/i18n";

// 翻译 key 来自运行时数据(后端返回的诊断项、风险说明、测试数据类型等),
// 编译期无法列举。nsh 0.9 起 t() 只接受 locales 里已声明的 key,这里统一放宽;
// 缺失的 key 在运行时仍按 nsh 的规则回退显示 key 本身。
export const tDyn = (key: string, options?: Record<string, string | number>): string =>
  (t as (key: string, options?: Record<string, string | number>) => string)(key, options);
