use super::beans::{BeanIndex, Location};
use anyhow::Result;
use lsp::LanguageServer;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct SpringMainClass {
    pub module: String,
    pub ty: String,
    pub location: Location,
}

async fn find(java: &LanguageServer, bean: &super::beans::Bean) -> Result<Option<SpringMainClass>> {
    let methods = crate::java_project::entry::main_methods(java, &bean.location.path).await?;
    Ok(methods
        .into_iter()
        .find(|method| method.class_range == bean.location.range)
        .map(|method| SpringMainClass {
            module: bean.module.clone(),
            ty: bean.ty.clone(),
            location: Location {
                path: bean.location.path.clone(),
                range: method.method_range,
            },
        }))
}

pub(super) async fn discover(
    java: Arc<LanguageServer>,
    index: Arc<BeanIndex>,
) -> Vec<SpringMainClass> {
    let mut result = Vec::new();
    for bean in index.beans.iter().filter(|bean| bean.boot && !bean.test) {
        match find(&java, bean).await {
            Ok(Some(main)) => result.push(main),
            Ok(None) => {}
            Err(error) => log::warn!("Cannot confirm Spring entry point: {error}"),
        }
    }
    result
}
