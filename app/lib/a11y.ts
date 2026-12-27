// 用 View 拼出来的可点区域的键盘操作。带 onPress 的 View 本身就是 Tab 停靠点,回车 / 空格会触发 onPress
// (此时 PressEvent.clickCount 为 0);这里补上 onPress 表达不了的键:双击才执行的行用回车执行、标签条的方向键等。
// 用 nsh keymap 的 `forFocus`:只在该视图持有键盘焦点期间绑定,先于它的 onPress 拿到按键并消费掉
// (平台不再做默认处理,外层 Scroll 不会跟着滚),失焦或组件卸载即解绑。

import { cleanup, keymap } from "nsh";

/** 在组件(或列表行)渲染时调用一次,把返回的 onFocus / onBlur 挂到可聚焦的 View 上:
 *  该 View 聚焦期间按下 `table` 里的键(keymap 写法:`"enter"`、`"left"`、`"home"`)时调用对应处理函数。 */
export function focusKeys(table: Record<string, () => void>): { onFocus: () => void; onBlur: () => void } {
  let off: (() => void) | null = null;
  const unbind = () => {
    off?.();
    off = null;
  };
  cleanup(unbind);
  return {
    onFocus: () => {
      unbind();
      off = keymap.bind(
        Object.fromEntries(Object.entries(table).map(([k, run]) => [k, () => run()])),
        { forFocus: true, repeat: false },
      );
    },
    onBlur: unbind,
  };
}
