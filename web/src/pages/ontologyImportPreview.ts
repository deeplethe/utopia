import type { PlannedItem } from "../api";
import { S } from "../i18n";

/** 一条属性的去向说明：键 + 为什么与文件说的不一样 */
export interface AttributeDetail {
  key: string;
  reason: string;
}

/** 属性这一条**与文件说的不一样**的说明。
 *
 * 服务端已经把这个理由算好了（`AttrNote`），这里只把它摆出来。预览只给一个
 * 数字时（「跳过 3」），人不知道该改本体的哪里——域没写、域不在这个库里、值域
 * 用不了，三种要改的地方不一样
 *
 * 照文件说的建（`datatype`）与「没写值域、按文本建」（`no_range`）都与文件说的
 * 相符，没有要提醒的地方 */
export function attributeDetails(items: PlannedItem[]): AttributeDetail[] {
  return items.flatMap((i) => {
    const outcome = i.attr?.outcome;
    if (!outcome) return [];
    if (outcome === "datatype" || outcome === "no_range") return [];
    const reason = S.ontology.importAttrOutcome[outcome] ?? outcome;
    return [
      {
        key: i.key,
        reason: i.attr?.detail ? `${reason} (${i.attr.detail})` : reason,
      },
    ];
  });
}
