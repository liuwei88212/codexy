use super::*;

/// 原生压缩状态可能覆盖此前声明的工具作用域；普通生成请求需要在恢复状态后
/// 重放已有声明。只移动最后一次压缩之前的声明，不改工具定义或其它历史项。
pub(super) fn rehydrate_native_tool_manifest(body: &mut Value) -> bool {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return false;
    };
    let Some(compaction_index) = items.iter().rposition(|item| item["type"] == "compaction") else {
        return false;
    };
    if !items[..compaction_index]
        .iter()
        .any(|item| item["type"] == "additional_tools")
    {
        return false;
    }

    let mut reordered = Vec::with_capacity(items.len());
    let mut declarations = Vec::new();
    for (index, item) in std::mem::take(items).into_iter().enumerate() {
        if index < compaction_index && item["type"] == "additional_tools" {
            declarations.push(item);
        } else {
            reordered.push(item);
            if index == compaction_index {
                reordered.append(&mut declarations);
            }
        }
    }
    *items = reordered;
    true
}
