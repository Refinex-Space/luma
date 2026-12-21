import com.example.crm.Customer;
import com.example.crm.CustomerMapper;
import com.example.store.AccountRepository;
import com.example.store.CustomerRepository;
import org.apache.ibatis.builder.xml.XMLMapperBuilder;
import org.apache.ibatis.session.Configuration;
import org.hibernate.boot.MetadataSources;
import org.hibernate.boot.registry.StandardServiceRegistryBuilder;
import org.springframework.data.repository.core.support.DefaultRepositoryMetadata;
import org.springframework.data.repository.query.parser.PartTree;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;

/**
 * 用各框架自己的只读元数据核对多模块样例，不创建会话或执行查询。
 *
 * @author refinex
 */
public final class OrmOracle {
    /**
     * 此校验程序仅由命令行参数驱动。
     */
    private OrmOracle() {
    }

    /**
     * 对照领域类型、派生属性路径、实体物理列与 Mapper 注册信息。
     *
     * @param args 第一个参数为 Hibernate 映射路径，第二个参数为 Mapper 路径
     * @throws IOException 样例映射文件不可读时抛出
     */
    public static void main(String[] args) throws IOException {
        var registry = new StandardServiceRegistryBuilder()
                .applySetting("hibernate.boot.allow_jdbc_metadata_access", "false")
                .applySetting("hibernate.dialect", "org.hibernate.dialect.PostgreSQLDialect")
                .build();
        try {
            var metadata = new MetadataSources(registry)
                    .addAnnotatedClass(Customer.class)
                    .addAnnotatedClass(com.example.crm.Organization.class)
                    .addAnnotatedClass(com.example.crm.Account.class)
                    .addFile(Path.of(args[0]).toFile())
                    .buildMetadata();
            for (var entity : metadata.getEntityBindings()) {
                System.out.println(
                        "entity " + entity.getClassName() + " " + entity.getTable().getName());
                System.out.println("id " + entity.getIdentifierProperty().getName());
                for (var property : entity.getProperties()) {
                    System.out.println(
                            "property " + entity.getClassName() + " " + property.getName()
                                    + " " + property.getColumns());
                }
            }
        } finally {
            StandardServiceRegistryBuilder.destroy(registry);
        }
        for (var repository : new Class<?>[]{CustomerRepository.class, AccountRepository.class}) {
            var domain = new DefaultRepositoryMetadata(repository).getDomainType();
            System.out.println("repository " + repository.getName() + " " + domain.getName());
        }
        var tree = new PartTree("findByLoginAndOrganization_NameOrderByIdDesc", Customer.class);
        for (var part : tree.getParts()) {
            System.out.println("predicate " + part.getProperty().toDotPath());
        }
        System.out.println("sort " + tree.getSort());
        var configuration = new Configuration();
        try (var input = Files.newInputStream(Path.of(args[1]))) {
            new XMLMapperBuilder(
                    input, configuration, "CustomerMapper.xml",
                    configuration.getSqlFragments()
            ).parse();
        }
        var statement = configuration.getMappedStatement(
                CustomerMapper.class.getName() + ".findOne");
        System.out.println("mapper " + statement.getId() + " " + configuration.hasMapper(
                CustomerMapper.class));
        var result = statement.getResultMaps().getFirst();
        System.out.println("result " + result.getType().getName());
        for (var mapping : result.getResultMappings()) {
            System.out.println("column " + mapping.getProperty() + " " + mapping.getColumn());
        }
        for (var parameter : statement.getBoundSql(1L).getParameterMappings()) {
            System.out.println("parameter " + parameter.getProperty());
        }
    }
}
