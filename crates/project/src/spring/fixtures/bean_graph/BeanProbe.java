package sample;

import org.springframework.beans.factory.FactoryBean;
import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.beans.factory.annotation.Qualifier;
import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;
import org.springframework.context.annotation.Bean;
import org.springframework.context.annotation.Configuration;
import org.springframework.context.annotation.Lazy;
import org.springframework.context.annotation.Primary;
import org.springframework.context.annotation.Profile;
import org.springframework.stereotype.Component;

/**
 * 让同一对路由分别经工厂方法和组件注入，核对两种定义的依赖归属。
 *
 * @author refinex
 */
@Configuration(proxyBeanMethods = false)
public class BeanProbe {
    /**
     * 允许容器在调用工厂方法前创建配置对象。
     */
    public BeanProbe() {
    }

    /**
     * 工厂名与方法名刻意不同，便于验证定义定位和两个参数的独立解析。
     *
     * @param base 未指定名称时的默认路由
     * @param backup 按组件名称指定的后备路由
     * @return 保留实际注入实例的组合
     */
    @Bean("routeSummary")
    public RouteSummary buildSummary(Route base, @Qualifier("backupRoute") Route backup) {
        return new RouteSummary(base, backup);
    }
}

/**
 * 所有环境共享的注入类型，候选数量随环境和属性改变。
 *
 * @author refinex
 */
interface Route {
}

/**
 * 为无名称约束的单值注入提供唯一首选项。
 *
 * @author refinex
 */
@Component
@Primary
class PrimaryRoute implements Route {
    /**
     * 构造不额外依赖其他组件的默认实现。
     */
    PrimaryRoute() {
    }
}

/**
 * 始终可由限定符选中，即使另一个实现声明为首选。
 *
 * @author refinex
 */
@Component
class BackupRoute implements Route {
    /**
     * 创建可按名称查找的独立后备实例。
     */
    BackupRoute() {
    }
}

/**
 * 仅开发环境可以使用的路由。
 *
 * @author refinex
 */
@Component
@Profile("dev")
class DevRoute implements Route {
    /**
     * 为开发环境创建独立的路由实例。
     */
    DevRoute() {
    }
}

/**
 * 在未激活开发环境时替换开发路由。
 *
 * @author refinex
 */
@Component
@Profile("!dev")
class StandardRoute implements Route {
    /**
     * 为非开发环境提供默认候选之外的路由。
     */
    StandardRoute() {
    }
}

/**
 * 通过独立开关加入候选集合，避免把开关变化误认为环境切换。
 *
 * @author refinex
 */
@Component
@ConditionalOnProperty(prefix = "probe", name = "enabled", havingValue = "true")
class EnabledRoute implements Route {
    /**
     * 在功能开关生效时提供额外的路由实例。
     */
    EnabledRoute() {
    }
}

/**
 * 同时保留单构造器、字段和方法两个参数实际收到的路由。
 *
 * @author refinex
 */
@Component
class RouteClient {
    /**
     * 保存构造时解析的默认实现。
     */
    final Route constructed;

    /**
     * 保存按名称解析的后备实现。
     */
    @Autowired
    @Qualifier("backupRoute")
    Route pinned;

    /**
     * 保存方法第一个参数的限定结果。
     */
    Route boundBackup;

    /**
     * 保存同一方法未限定的第二个参数。
     */
    Route boundDefault;

    /**
     * 不显式标注注入，验证单构造器识别。
     *
     * @param direct 从多个实现中选择的首选路由
     */
    RouteClient(Route direct) {
        constructed = direct;
    }

    /**
     * 在一次调用中对同类型的两个参数使用不同的选择规则。
     *
     * @param forced 明确指定的后备实现
     * @param fallback 自动解析的默认实现
     */
    @Autowired
    void bind(@Qualifier("backupRoute") Route forced, Route fallback) {
        boundBackup = forced;
        boundDefault = fallback;
    }
}

/**
 * 保留工厂参数以便按实例身份核验两个注入结果。
 *
 * @author refinex
 */
class RouteSummary {
    /**
     * 来自工厂方法的默认路由。
     */
    final Route selected;

    /**
     * 来自工厂方法的后备路由。
     */
    final Route alternative;

    /**
     * 固定本次创建时的候选选择。
     *
     * @param selected 未限定参数的解析结果
     * @param alternative 按名称限定参数的解析结果
     */
    RouteSummary(Route selected, Route alternative) {
        this.selected = selected;
        this.alternative = alternative;
    }
}

/**
 * 两个实现都没有优先级，供单值注入失败对照。
 *
 * @author refinex
 */
interface Codec {
}

/**
 * 第一种编码器，与另一实现处于同等优先级。
 *
 * @author refinex
 */
@Component
class TextCodec implements Codec {
    /**
     * 构造与二进制编码器相互独立的文本编码器。
     */
    TextCodec() {
    }
}

/**
 * 第二种编码器，名称与未限定参数不匹配。
 *
 * @author refinex
 */
@Component
class BinaryCodec implements Codec {
    /**
     * 构造与文本编码器竞争同一注入点的实现。
     */
    BinaryCodec() {
    }
}

/**
 * 推迟到显式请求时才触发歧义，避免阻断其他样本初始化。
 *
 * @author refinex
 */
@Lazy
@Component
class AmbiguousClient {
    /**
     * 使用不匹配任何候选名称的参数，排除按名称回退。
     *
     * @param encoder 应由容器唯一确定的编码器
     */
    AmbiguousClient(Codec encoder) {
    }
}

/**
 * 仅由运行时工厂创建，没有独立组件定义。
 *
 * @author refinex
 */
class RuntimeProduct {
    /**
     * 由工厂在收到产品请求时创建实际实例。
     */
    RuntimeProduct() {
    }
}

/**
 * 对外只声明通用对象，不能从工厂名称推定产品类型。
 *
 * @author refinex
 */
@Component
class DynamicFactory implements FactoryBean<Object> {
    /**
     * 使容器能在不创建产品的情况下实例化工厂。
     */
    DynamicFactory() {
    }

    /**
     * 显式请求工厂产品时才构造具体对象。
     *
     * @return 本次创建的运行时产品
     */
    @Override
    public Object getObject() {
        return new RuntimeProduct();
    }

    /**
     * 模拟无法提前披露产品类型的工厂。
     *
     * @return 始终为 null，表示类型未知
     */
    @Override
    public Class<?> getObjectType() {
        return null;
    }
}

/**
 * 允许无法预知工厂产品类型时仍能完成容器初始化。
 *
 * @author refinex
 */
@Component
class ProductClient {
    /**
     * 构造不强制要求产品已知的接收方。
     */
    ProductClient() {
    }

    /**
     * 没有可按产品类型匹配的候选时保持为空。
     */
    @Autowired(required = false)
    RuntimeProduct product;
}

/**
 * 通过字段依赖与对端形成环，实际创建结果取决于容器策略。
 *
 * @author refinex
 */
@Component
class LeftLink {
    /**
     * 先创建左端，待容器执行字段注入时再绑定右端。
     */
    LeftLink() {
    }

    /**
     * 循环依赖中从左端到右端的引用。
     */
    @Autowired
    RightLink peer;
}

/**
 * 回指左端，便于验证依赖方向与反向查询。
 *
 * @author refinex
 */
@Component
class RightLink {
    /**
     * 先创建右端，以便容器在字段注入时解析回指。
     */
    RightLink() {
    }

    /**
     * 循环依赖中从右端到左端的引用。
     */
    @Autowired
    LeftLink peer;
}
