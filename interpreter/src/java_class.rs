use crate::{HeapValue, instruction::Instruction, java_types::SimpleType};

#[derive(Clone, Debug)]
pub struct Class {
    pub name: String,
    pub methods: Box<[Method]>,
    pub non_static_fields: Box<[(String, SimpleType)]>,
    pub static_fields: Box<[(String, SimpleType)]>,
}

impl Class {
    pub fn get_method(&self, name: &str) -> Option<&Method> {
        self.methods.iter().find(|m| m.id.name == name)
    }

    pub fn new_object(&self) -> HeapValue {
        HeapValue::Object {
            name: self.name.clone(),
            fields: self
                .non_static_fields
                .iter()
                .map(|(k, v)| (k.clone(), HeapValue::default_val(v)))
                .collect(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Method {
    pub id: MethodId,
    pub instructions: Box<[Instruction]>,
    pub is_static: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MethodId {
    pub name: String,
    pub params: Box<[SimpleType]>,
    pub ret_ty: Option<SimpleType>,
}
